//! Rust-owned desktop session.
//!
//! [`SessionManager`] owns the access token, the refresh token and the
//! keyring entry. The webview only ever receives the access token
//! ([`AuthInfo`]); the refresh token never leaves Rust. Refreshes are
//! single-flight because the server rotates the refresh token on every use:
//! two parallel refreshes with the same token would invalidate the session.

pub mod attempts;
pub mod pre_session;
pub mod store;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError, RwLock as StdRwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use attempts::AttemptVerifiers;
pub use pre_session::{PreSessionKind, PreSessionSecrets};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
pub use store::{KeyringTokenStore, StoreError, StoredSession, TokenStore};
use tokio::sync::{broadcast, watch, Mutex, MutexGuard, Notify, RwLock};
use tracing::{info, warn};

use crate::{AuthState, User, UserStatus};

/// How long session restore waits for the server before reporting a network error.
///
/// Generous on purpose: the webview keeps the stored login and retries after a
/// `network_error`. An answer that arrives later is still committed by the
/// rotation task, so a slow start costs a retry, never the login.
const RESTORE_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one refresh waits for its answer. The server repeats a lost
/// answer for two minutes, so give up early and ask again.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(10);
/// How long ending a replaced session at its server may take altogether.
const END_TIMEOUT: Duration = Duration::from_secs(10);

// ============================================================================
// Wire and result types
// ============================================================================

/// Registration request from the frontend.
#[derive(Deserialize)]
pub struct RegisterRequest {
    pub server_url: String,
    pub username: String,
    pub email: Option<String>,
    pub password: String,
    pub display_name: Option<String>,
    /// The server's one-time setup code (only for its first account).
    #[serde(default)]
    pub setup_code: Option<String>,
}

// Only the server: nothing a person typed goes to a log.
impl std::fmt::Debug for RegisterRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisterRequest")
            .field("server_url", &self.server_url)
            .finish_non_exhaustive()
    }
}

/// Token pair returned by `/auth/login`, `/auth/register`, `/auth/refresh`
/// and the OIDC callback.
#[derive(Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: u64,
    #[serde(default)]
    pub setup_required: bool,
    /// C27: the session's id, assurance and absolute cap (absent on older servers).
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub assurance: Option<String>,
    #[serde(default)]
    pub absolute_expires_at: Option<String>,
}

impl std::fmt::Debug for TokenResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TokenResponse")
            .field("access_token", &"[REDACTED]")
            .field("refresh_token", &"[REDACTED]")
            .field("expires_in", &self.expires_in)
            .field("session_id", &self.session_id)
            .field("assurance", &self.assurance)
            .finish_non_exhaustive()
    }
}

/// What the webview needs to call the API itself: base URL and access token.
#[derive(Clone, Serialize, PartialEq, Eq)]
pub struct AuthInfo {
    pub server_url: String,
    pub access_token: String,
    pub expires_at_ms: u64,
}

impl std::fmt::Debug for AuthInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AuthInfo")
            .field("server_url", &self.server_url)
            .field("access_token", &"[REDACTED]")
            .field("expires_at_ms", &self.expires_at_ms)
            .finish()
    }
}

/// Result of login, registration and OIDC login.
#[derive(Debug, Serialize)]
pub struct AuthResult {
    /// Raw `/auth/me` JSON, so the webview gets every field.
    pub user: Value,
    pub setup_required: bool,
    /// `false` when the OS keyring refused the refresh token: the user stays
    /// signed in for this run but has to sign in again after a restart.
    pub persisted: bool,
    /// The session's identity generation when it was installed: the
    /// webview names it to end exactly this session if it turns out to be
    /// unwanted (`logout_if_current`, Codex review M2). Not a secret.
    pub session_generation: u64,
}

/// Result of a session restore attempt (`get_current_user`).
#[derive(Debug, Serialize)]
pub struct SessionRestoreResult {
    pub user: Option<Value>,
    /// `"session_expired"`, `"network_error"` or `"keyring_unavailable"` (the
    /// stored login could not be read); `None` on success or when there was
    /// no stored session.
    pub error_reason: Option<String>,
}

impl SessionRestoreResult {
    fn empty(error_reason: Option<&str>) -> Self {
        Self {
            user: None,
            error_reason: error_reason.map(str::to_string),
        }
    }
}

/// Session failures. `Display` strings are shown to the user by the webview.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// The server could not be reached (transient).
    #[error("Connection failed: {0}")]
    Network(String),
    /// The refresh token was rejected or there is no session: sign in again.
    #[error("Session expired")]
    Expired,
    /// Any other non-success response: (status, bare server code or message).
    #[error("{1}")]
    Server(u16, String),
    /// Rejected locally without contacting the server.
    #[error("{0}")]
    InvalidRequest(String),
    /// A bearer request named another server than the signed-in one; nothing
    /// was sent (the access token never leaves for a foreign server).
    #[error("SESSION_SERVER_MISMATCH")]
    ServerMismatch,
    /// The restore was given up for a sign-in; its session is being ended.
    #[error("RESTORE_ABANDONED")]
    RestoreAbandoned,
}

/// Why the server ended a session on refresh (C27 refresh errors).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EndReason {
    /// Rejected, inactive or past its absolute cap (`SESSION_EXPIRED`, `INVALID_TOKEN`, …).
    Expired,
    /// The refresh token was used twice (`SESSION_REUSED`).
    Reused,
}

/// Events the refresh scheduler reports to the webview.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    TokenRefreshed(AuthInfo),
    Expired(EndReason),
    /// The renewed login could not be stored: it will not survive a restart.
    /// Sent once until storing works again.
    NotRemembered,
}

/// A refresh the server refused for good, or any other failure.
enum RefreshError {
    Rejected(EndReason),
    Other(SessionError),
}

/// `/auth/me` fields the Rust side needs (`AuthState.user`).
#[derive(Deserialize)]
struct UserResponse {
    id: String,
    username: String,
    display_name: String,
    email: Option<String>,
    avatar_url: Option<String>,
    status: String,
    mfa_enabled: bool,
}

impl From<UserResponse> for User {
    fn from(r: UserResponse) -> Self {
        Self {
            id: r.id,
            username: r.username,
            display_name: r.display_name,
            avatar_url: r.avatar_url,
            email: r.email,
            mfa_enabled: r.mfa_enabled,
            status: match r.status.as_str() {
                "online" => UserStatus::Online,
                "away" => UserStatus::Away,
                "busy" => UserStatus::Busy,
                _ => UserStatus::Offline,
            },
        }
    }
}

// ============================================================================
// Helpers
// ============================================================================

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A transport failure, without the request URL (it crosses IPC; Codex
/// review m6: no URL, whatever it carries, reaches the webview).
fn network(e: &reqwest::Error) -> SessionError {
    let text = e.to_string();
    SessionError::Network(match e.url() {
        Some(url) => text.replace(url.as_str(), "[url]"),
        None => text,
    })
}

/// The `error` code of a JSON error body, e.g. `MFA_REQUIRED`. Trimmed and
/// upper-cased: the server is moving all codes to `UPPER_SNAKE`, so comparisons
/// must hold for either casing.
fn error_code(body: &str) -> Option<String> {
    serde_json::from_str::<Value>(body)
        .ok()?
        .get("error")?
        .as_str()
        .map(|code| code.trim().to_uppercase())
}

fn server_error(status: u16, body: &str) -> SessionError {
    let message = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("message")
                .or_else(|| v.get("error"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| format!("Server error ({status})"));
    SessionError::Server(status, message)
}

fn invalid_response(status: u16, e: &dyn std::fmt::Display) -> SessionError {
    SessionError::Server(status, format!("Invalid response from server: {e}"))
}

/// Whether requests may go to `url`: `https`, or `http` to this computer (a
/// server under development). The same rule as the address field
/// (`client/src/lib/serverAddress.ts`).
///
/// Never the app's own address on Windows, whatever its scheme.
fn is_allowed_server(url: &url::Url) -> bool {
    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    if url
        .host_str()
        .is_some_and(|host| host.trim_end_matches('.') == "tauri.localhost")
    {
        return false;
    }
    match url.scheme() {
        "https" => url.has_host(),
        "http" => matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]")),
        _ => false,
    }
}

/// Validate a server base URL (`https://host[:port][/prefix]`; plain `http`
/// only for this computer) and return its one spelling: scheme and host in
/// lower case, no default port, no trailing slash. A query, a fragment, user
/// info, whitespace and control characters are refused.
///
/// An address already spelled that way comes back unchanged, byte for byte:
/// the keyring entries of stored logins are named after it.
pub fn normalize_server_url(raw: &str) -> Result<String, SessionError> {
    canonical_server_url(raw.trim())
        .ok_or_else(|| SessionError::InvalidRequest("Invalid server URL".to_string()))
}

fn canonical_server_url(text: &str) -> Option<String> {
    // The parser drops tabs and line breaks and repairs backslashes; an address
    // that needs that is not one a person meant.
    let refused = |c: char| c.is_control() || c.is_whitespace() || matches!(c, '\\' | '?' | '#');
    if text.contains(refused) {
        return None;
    }
    // Also empty user info (`https://@host`), which the parser hides.
    let authority = text.split_once("://").map_or(text, |(_, rest)| rest);
    if authority.split('/').next()?.contains('@') {
        return None;
    }
    let url = url::Url::parse(text)
        .ok()
        .filter(|url| is_allowed_server(url))?;
    let mut address = format!("{}://{}", url.scheme(), url.host_str()?);
    // `None` for the scheme's default port.
    if let Some(port) = url.port() {
        address.push_str(&format!(":{port}"));
    }
    address.push_str(url.path().trim_end_matches('/'));
    Some(address)
}

fn parse_user(value: &Value) -> Result<User, SessionError> {
    UserResponse::deserialize(value)
        .map(User::from)
        .map_err(|e| invalid_response(200, &e))
}

/// The only requests the webview may send with the refresh token attached
/// (the server identifies the current session by it). Exact matches only.
fn allowed_session_request(method: &str, path: &str) -> Option<reqwest::Method> {
    match (method, path) {
        ("GET", "/auth/sessions") => Some(reqwest::Method::GET),
        ("DELETE", "/auth/sessions") => Some(reqwest::Method::DELETE),
        ("POST", "/auth/me/password") => Some(reqwest::Method::POST),
        ("DELETE", p) => p
            .strip_prefix("/auth/sessions/")
            .filter(|id| id.len() == 36 && uuid::Uuid::parse_str(id).is_ok())
            .map(|_| reqwest::Method::DELETE),
        _ => None,
    }
}

// ============================================================================
// Session manager
// ============================================================================

#[derive(Clone)]
struct Session {
    server_url: String,
    access_token: String,
    refresh_token: String,
    expires_at_ms: u64,
    /// Raw `/auth/me` JSON; `None` until the profile was fetched.
    user: Option<Value>,
}

impl Session {
    fn from_tokens(server_url: &str, tokens: &TokenResponse, user: Option<Value>) -> Self {
        Self {
            server_url: server_url.to_string(),
            access_token: tokens.access_token.clone(),
            refresh_token: tokens.refresh_token.clone(),
            expires_at_ms: now_ms().saturating_add(tokens.expires_in.saturating_mul(1000)),
            user,
        }
    }

    /// The stored login before its first rotation: only the refresh token is
    /// known, so the access token is empty and already expired. `base` is its
    /// server address in the normalized spelling.
    fn from_stored(stored: &StoredSession, base: String) -> Self {
        Self {
            server_url: base,
            access_token: String::new(),
            refresh_token: stored.refresh_token.clone(),
            expires_at_ms: 0,
            user: None,
        }
    }

    fn auth_info(&self) -> AuthInfo {
        AuthInfo {
            server_url: self.server_url.clone(),
            access_token: self.access_token.clone(),
            expires_at_ms: self.expires_at_ms,
        }
    }

    fn stored(&self) -> StoredSession {
        StoredSession {
            server_url: self.server_url.clone(),
            refresh_token: self.refresh_token.clone(),
        }
    }
}

/// Owner of the desktop session: tokens, keyring, refresh.
///
/// A cheap handle around shared state so a token rotation can finish on its
/// own task even when the caller that started it is dropped (see
/// [`SessionManager::refresh_locked`]).
pub struct SessionManager {
    inner: Arc<SessionInner>,
}

impl std::ops::Deref for SessionManager {
    type Target = SessionInner;

    fn deref(&self) -> &SessionInner {
        &self.inner
    }
}

/// State shared by [`SessionManager`] and its rotation tasks.
pub struct SessionInner {
    http: reqwest::Client,
    store: Arc<dyn TokenStore>,
    /// Shared with `AppState.auth`, which older commands still read.
    legacy: Arc<RwLock<AuthState>>,
    session: StdRwLock<Option<Session>>,
    /// Serializes every token mutation (refresh, sign-in, sign-out).
    refresh_lock: Mutex<()>,
    /// Wakes the refresh scheduler when the session changes.
    changed: Notify,
    /// A refresh got no usable answer: the server may have rotated the token
    /// already, so the scheduler asks again at once instead of waiting for
    /// the access token to run out.
    refresh_owed: AtomicBool,
    /// The webview knows that this session is not stored (the sign-in result
    /// or [`SessionEvent::NotRemembered`] said so).
    not_remembered: AtomicBool,
    /// What decides whether a restore still running may install its session.
    restore_gate: StdMutex<RestoreGate>,
    /// Stored logins that could not be removed yet.
    leftovers: StdMutex<Leftovers>,
    /// Bumped whenever a different session starts or the session ends, so a
    /// slow operation can tell that the session it started with is gone.
    generation: watch::Sender<u64>,
    /// Token refreshes and server-side session ends, from any code path.
    events: broadcast::Sender<SessionEvent>,
    /// Verifiers of the login attempts this app started (C27, SM1).
    attempts: AttemptVerifiers,
    /// Account-request OIDC verifier and registration ticket (C27).
    pre_session: PreSessionSecrets,
    /// Held by a running token rotation for its whole duration. Taken (and
    /// released) after `refresh_lock` by [`SessionManager::lock`], so a
    /// rotation whose caller was dropped still finishes before anyone else
    /// touches the tokens.
    rotation: Arc<Mutex<()>>,
}

/// A restore installs its session only while nobody has given it up and no
/// sign-in is taking its place. Held while a restore or a refresh commits, so
/// a sign-in either comes before that (and wins) or replaces the restored
/// session, and a restore that was given up stays gone.
#[derive(Default)]
struct RestoreGate {
    /// Raised when the person gives the restore up; a restore keeps the number
    /// it started with.
    abandoned: u64,
    /// Sign-ins that have their tokens and are not installed yet.
    sign_ins: usize,
}

/// A sign-in on its way in: until it is dropped no restore commits.
struct SignInWaiting<'a>(&'a SessionInner);

impl Drop for SignInWaiting<'_> {
    fn drop(&mut self) {
        self.0.restore_gate().sign_ins -= 1;
    }
}

/// What a locked keyring left behind. Removed before the next login is stored:
/// otherwise a later start would bring back a login that was replaced.
#[derive(Default)]
struct Leftovers {
    /// The stored login could not be read when a sign-in replaced it.
    unread: bool,
    /// Servers whose entry could not be removed.
    uncleared: Vec<String>,
}

/// Proof that the caller holds `refresh_lock`.
type LockGuard<'a> = MutexGuard<'a, ()>;

/// A session nobody uses any more, to be ended at its own server.
enum Ending {
    /// Its access token is known.
    Known(Session),
    /// Only its stored refresh token is known.
    Stored(StoredSession),
}

/// Why tokens are rotated; decides how the result is committed.
enum Rotation {
    /// A signed-in session gets a new token pair: same identity, the webview
    /// hears about it through `SessionEvent`s.
    Refresh,
    /// App start: the stored refresh token becomes the session (new identity,
    /// legacy server URL set). No refresh events: the restore result carries
    /// the outcome, and a rejected token only clears the store.
    Restore {
        /// The [`RestoreGate::abandoned`] number the restore started with.
        started: u64,
        /// The spelling of the server address the login is stored under. The
        /// renewed login is stored under the normalized one.
        entry: String,
    },
}

impl SessionInner {
    fn generation(&self) -> u64 {
        *self.generation.borrow()
    }

    fn publish(&self, event: SessionEvent) {
        // No subscriber (tests, before setup) is fine.
        let _ = self.events.send(event);
    }

    fn snapshot(&self) -> Option<Session> {
        self.session
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Replace the session. `new_identity` marks a different session (sign-in,
    /// restore, sign-out) as opposed to a token rotation of the same one.
    fn set_session(&self, session: Option<Session>, new_identity: bool) {
        *self.session.write().unwrap_or_else(PoisonError::into_inner) = session;
        if new_identity {
            self.generation.send_modify(|g| *g += 1);
        }
        self.refresh_owed.store(false, Ordering::SeqCst);
        self.changed.notify_one();
    }

    fn restore_gate(&self) -> std::sync::MutexGuard<'_, RestoreGate> {
        self.restore_gate
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn leftovers(&self) -> std::sync::MutexGuard<'_, Leftovers> {
        self.leftovers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// A sign-in has its tokens: from here on no restore takes its place.
    fn sign_in_waiting(&self) -> SignInWaiting<'_> {
        self.restore_gate().sign_ins += 1;
        SignInWaiting(self)
    }

    /// Install the session a restore got, unless the person signs in instead.
    /// Then its `entry` goes and `None` is returned. `Some(persisted)` otherwise.
    fn commit_restored(
        self: &Arc<Self>,
        session: &Session,
        started: u64,
        entry: &str,
    ) -> Option<bool> {
        let gate = self.restore_gate();
        if gate.abandoned != started || gate.sign_ins > 0 {
            self.clear_stored(entry);
            return None;
        }
        let persisted = self.persist(session);
        if entry != session.server_url {
            self.clear_stored(entry);
        }
        self.set_session(Some(session.clone()), true);
        Some(persisted)
    }

    /// Install the new tokens of the current session. `None` if it is gone:
    /// only [`SessionManager::abandon_restore`] removes one during a rotation.
    fn commit_refreshed(self: &Arc<Self>, session: &Session) -> Option<bool> {
        let _gate = self.restore_gate();
        self.snapshot()?;
        let persisted = self.persist(session);
        self.set_session(Some(session.clone()), false);
        self.publish(SessionEvent::TokenRefreshed(session.auth_info()));
        Some(persisted)
    }

    /// Persist the refresh token; `false` if the keyring refused it. Then the
    /// entry is removed (best effort): it holds a token the server has
    /// replaced, and presenting that at the next start would look like a copy.
    fn persist(self: &Arc<Self>, session: &Session) -> bool {
        let saved = self
            .remove_leftovers(Some(session))
            .and_then(|()| self.store.save(&session.stored()));
        match saved {
            Ok(()) => true,
            Err(e) => {
                warn!(error = %e, "Could not save the login in the OS keyring; it will not survive a restart");
                self.clear_stored(&session.server_url);
                false
            }
        }
    }

    /// Remove the stored login for `server_url` (best effort; one that stays is
    /// removed when the next login is stored).
    fn clear_stored(&self, server_url: &str) {
        if let Err(e) = self.store.clear(server_url) {
            warn!(error = %e, "Could not remove the stored login from the OS keyring");
            let mut left = self.leftovers();
            if !left.uncleared.iter().any(|s| s == server_url) {
                left.uncleared.push(server_url.to_string());
            }
        }
    }

    /// Before `session` is stored: remove what a locked keyring kept us from
    /// removing. While the entry of a replaced login cannot be read, nothing is
    /// stored: that would only hide it. Without a `session` (sign-out) every
    /// leftover goes.
    fn remove_leftovers(self: &Arc<Self>, session: Option<&Session>) -> Result<(), StoreError> {
        let mut left = self.leftovers();
        if left.unread {
            let stored = self.store.load()?;
            left.unread = false;
            let own = session.map(|s| s.refresh_token.as_str());
            if let Some(stored) = stored.filter(|s| Some(s.refresh_token.as_str()) != own) {
                left.uncleared.push(stored.server_url.clone());
                self.end_in_background(Ending::Stored(stored));
            }
        }
        // The session's own entry is replaced.
        let own = session.map(|s| s.server_url.as_str());
        left.uncleared
            .retain(|server| Some(server.as_str()) != own && self.store.clear(server).is_err());
        Ok(())
    }

    /// End a session at its server without anyone waiting for it: that server
    /// may be the one that does not answer.
    fn end_in_background(self: &Arc<Self>, ending: Ending) {
        let inner = self.clone();
        tokio::spawn(async move {
            let end = async {
                match &ending {
                    Ending::Known(s) => {
                        inner
                            .end_on_server(&s.server_url, &s.access_token, &s.refresh_token)
                            .await;
                    }
                    Ending::Stored(stored) => inner.end_stored_on_server(stored).await,
                }
            };
            if tokio::time::timeout(END_TIMEOUT, end).await.is_err() {
                warn!("The server of a replaced session did not answer in time");
            }
        });
    }

    /// `POST /auth/logout` for one session (its own bearer and refresh
    /// token). Failures are logged, never shown.
    async fn end_on_server(&self, base: &str, access_token: &str, refresh_token: &str) {
        let result = self
            .http
            .post(format!("{base}/auth/logout"))
            .timeout(END_TIMEOUT)
            .bearer_auth(access_token)
            .json(&json!({ "refresh_token": refresh_token }))
            .send()
            .await;
        match result {
            Ok(r) if r.status().is_success() => info!("Ended the session on the server"),
            Ok(r) => warn!(
                status = r.status().as_u16(),
                "Could not end the session on the server"
            ),
            Err(e) => warn!(error = %e, "Could not end the session on the server"),
        }
    }

    /// End a stored login that was never restored, at its own server and
    /// nowhere else (best effort). Signing out needs an access token, so the
    /// refresh token is traded for one first.
    async fn end_stored_on_server(&self, stored: &StoredSession) {
        let Ok(base) = normalize_server_url(&stored.server_url) else {
            return;
        };
        match self.call_refresh(&base, &stored.refresh_token).await {
            Ok(tokens) => {
                self.end_on_server(&base, &tokens.access_token, &tokens.refresh_token)
                    .await;
            }
            Err(RefreshError::Rejected(_)) => {}
            Err(RefreshError::Other(e)) => {
                warn!(error = %e, "Could not end the replaced login on its server");
            }
        }
    }

    /// Forget the session everywhere (caller holds `refresh_lock` or
    /// `rotation`). `Some(reason)` = the server rejected it (the webview is
    /// told via `SessionEvent::Expired`); `None` = user sign-out.
    async fn clear_session(&self, server_url: &str, expired: Option<EndReason>) {
        self.clear_stored(server_url);
        self.set_session(None, true);
        if let Some(reason) = expired {
            self.publish(SessionEvent::Expired(reason));
        }
        let mut auth = self.legacy.write().await;
        auth.access_token = None;
        auth.user = None;
    }

    /// `POST /auth/refresh`. 401/403 → rejected (`SESSION_REUSED` → reused,
    /// anything else → expired); everything else that fails is transient and
    /// leaves the stored token alone.
    async fn call_refresh(
        &self,
        base: &str,
        refresh_token: &str,
    ) -> Result<TokenResponse, RefreshError> {
        let response = self
            .http
            .post(format!("{base}/auth/refresh"))
            .timeout(REFRESH_TIMEOUT)
            .json(&json!({ "refresh_token": refresh_token }))
            .send()
            .await
            .map_err(|e| RefreshError::Other(network(&e)))?;
        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            let text = response.text().await.unwrap_or_default();
            let reason = if error_code(&text).as_deref() == Some("SESSION_REUSED") {
                EndReason::Reused
            } else {
                EndReason::Expired
            };
            return Err(RefreshError::Rejected(reason));
        }
        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(RefreshError::Other(server_error(status, &text)));
        }
        response
            .json()
            .await
            .map_err(|e| RefreshError::Other(invalid_response(status, &e)))
    }

    /// Rotate the tokens of `current` and commit them (memory, keyring,
    /// legacy state, event). Runs on its own task holding `rotation`.
    async fn rotate(
        self: &Arc<Self>,
        current: Session,
        kind: Rotation,
    ) -> Result<Session, SessionError> {
        let tokens = match self
            .call_refresh(&current.server_url, &current.refresh_token)
            .await
        {
            Ok(tokens) => tokens,
            Err(RefreshError::Rejected(reason)) => {
                match kind {
                    Rotation::Refresh if self.snapshot().is_none() => {
                        return Err(SessionError::RestoreAbandoned);
                    }
                    Rotation::Refresh => {
                        info!(?reason, "Refresh token rejected; session ended");
                        self.clear_session(&current.server_url, Some(reason)).await;
                    }
                    Rotation::Restore { entry, .. } => {
                        info!("Stored login was rejected by the server");
                        self.clear_stored(&entry);
                    }
                }
                return Err(SessionError::Expired);
            }
            Err(RefreshError::Other(e)) => {
                if matches!(kind, Rotation::Refresh) {
                    self.refresh_owed.store(true, Ordering::SeqCst);
                    self.changed.notify_one();
                }
                return Err(e);
            }
        };

        let session = Session::from_tokens(&current.server_url, &tokens, current.user);
        let restored = matches!(kind, Rotation::Restore { .. });
        let committed = match kind {
            Rotation::Refresh => self.commit_refreshed(&session),
            Rotation::Restore { started, entry } => self.commit_restored(&session, started, &entry),
        };
        let Some(persisted) = committed else {
            info!("A sign-in takes the place of the restored session; ending it");
            self.end_in_background(Ending::Known(session));
            return Err(SessionError::RestoreAbandoned);
        };
        if !self.not_remembered.swap(!persisted, Ordering::SeqCst) && !persisted {
            self.publish(SessionEvent::NotRemembered);
        }
        {
            let mut auth = self.legacy.write().await;
            // Unless the restore was given up since (`abandon_restore`).
            if self.snapshot().is_some() {
                auth.access_token = Some(tokens.access_token);
                if restored {
                    auth.server_url = Some(session.server_url.clone());
                }
            }
        }
        Ok(session)
    }
}

impl SessionManager {
    pub fn new(
        http: reqwest::Client,
        store: Arc<dyn TokenStore>,
        legacy: Arc<RwLock<AuthState>>,
    ) -> Self {
        Self {
            inner: Arc::new(SessionInner {
                http,
                store,
                legacy,
                session: StdRwLock::new(None),
                refresh_lock: Mutex::new(()),
                changed: Notify::new(),
                refresh_owed: AtomicBool::new(false),
                not_remembered: AtomicBool::new(false),
                restore_gate: StdMutex::default(),
                leftovers: StdMutex::default(),
                generation: watch::Sender::new(0),
                events: broadcast::channel(16).0,
                rotation: Arc::new(Mutex::new(())),
                attempts: AttemptVerifiers::default(),
                pre_session: PreSessionSecrets::default(),
            }),
        }
    }

    /// Take the token lock, after any rotation still running for a dropped
    /// caller has finished.
    async fn lock(&self) -> LockGuard<'_> {
        let guard = self.refresh_lock.lock().await;
        drop(self.rotation.lock().await);
        guard
    }

    #[cfg(test)]
    pub fn legacy_auth(&self) -> &Arc<RwLock<AuthState>> {
        &self.legacy
    }

    /// Session events (`TokenRefreshed`, `Expired`) for the webview bridge.
    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.events.subscribe()
    }

    /// Forget the session after a user sign-out (the webview is not told).
    async fn end_session(&self, _lock: &LockGuard<'_>, server_url: &str) {
        self.inner.clear_session(server_url, None).await;
    }

    /// Current base URL and access token, if signed in.
    pub fn auth_info(&self) -> Option<AuthInfo> {
        self.snapshot().map(|s| s.auth_info())
    }

    /// A desktop passkey flow request (C29 steps 2 and 6): `POST {base}{path}`
    /// with `X-Kaiku-Client: desktop`, plus the current session's bearer when
    /// `bearer` (step-up). Answers the JSON body; a refusal is
    /// `Server(status, CODE)` with the bare server code.
    async fn passkey_flow_post(
        &self,
        server_url: &str,
        path: &str,
        body: &Value,
        bearer: bool,
    ) -> Result<Value, SessionError> {
        let requested = normalize_server_url(server_url)?;
        let mut retried = false;
        let (status, text) = loop {
            // A bearer only ever goes to the session's own server: take the
            // snapshot first and refuse (sending nothing) when the caller
            // names another one.
            let session = if bearer {
                let session = self.snapshot().ok_or(SessionError::Expired)?;
                if normalize_server_url(&session.server_url)? != requested {
                    return Err(SessionError::ServerMismatch);
                }
                Some(session)
            } else {
                None
            };
            let base = session
                .as_ref()
                .map_or_else(|| requested.clone(), |s| s.server_url.clone());
            let mut request = self
                .http
                .post(format!("{base}{path}"))
                .header("X-Kaiku-Client", "desktop")
                .json(body);
            if let Some(session) = &session {
                request = request.bearer_auth(&session.access_token);
            }
            let response = request.send().await.map_err(|e| network(&e))?;
            let status = response.status().as_u16();
            // The access token can expire while the browser waits (up to
            // ten minutes). A 401 leaves the flow unspent (the server checks
            // the bearer before it takes the flow): refresh and retry once.
            if status == 401 && bearer && !retried {
                retried = true;
                self.refresh().await?;
                continue;
            }
            break (status, response.text().await.map_err(|e| network(&e))?);
        };
        if !(200..300).contains(&status) {
            return Err(match error_code(&text) {
                Some(code) => SessionError::Server(status, code),
                None => server_error(status, &text),
            });
        }
        serde_json::from_str(&text).map_err(|e| invalid_response(status, &e))
    }

    /// Start a desktop passkey flow (`POST /auth/passkeys/desktop/flows`).
    pub async fn start_passkey_flow(
        &self,
        server_url: &str,
        body: &Value,
        bearer: bool,
    ) -> Result<Value, SessionError> {
        self.passkey_flow_post(server_url, "/auth/passkeys/desktop/flows", body, bearer)
            .await
    }

    /// Redeem a desktop passkey hand-off with the flow's verifier
    /// (`POST /auth/passkeys/desktop/redeem`). The answer is returned as is;
    /// the caller checks `purpose` and `user_id` before adopting anything.
    pub async fn redeem_passkey_flow(
        &self,
        server_url: &str,
        flow_id: &str,
        code: &str,
        verifier: &str,
        bearer: bool,
    ) -> Result<Value, SessionError> {
        let body = json!({ "flow_id": flow_id, "code": code, "verifier": verifier });
        self.passkey_flow_post(server_url, "/auth/passkeys/desktop/redeem", &body, bearer)
            .await
    }

    /// Changes whenever another session replaces this one (sign-in,
    /// restore, sign-out); token rotations keep it.
    pub fn identity_generation(&self) -> u64 {
        self.generation()
    }

    /// Wait until the session of `generation` is no longer the current one
    /// (sign-out, another sign-in, another server). Returns at once if it
    /// already is not.
    pub async fn identity_changed(&self, generation: u64) {
        let mut current = self.generation.subscribe();
        // The sender lives as long as `self`, so this never fails.
        let _ = current.wait_for(|g| *g != generation).await;
    }

    /// The signed-in account's id (`/auth/me` `id`), if any.
    pub fn current_user_id(&self) -> Option<String> {
        self.snapshot()?
            .user?
            .get("id")?
            .as_str()
            .map(str::to_owned)
    }

    /// Take over a fresh token pair (attempt collect, TOTP step, and later
    /// LP's passkey sign-in): fetch the profile, store the refresh token,
    /// publish the session. A session that was live before ends on the server
    /// (best effort): signing in again never leaves the old one running (F1).
    pub async fn adopt_tokens(
        &self,
        server_url: &str,
        tokens: TokenResponse,
    ) -> Result<AuthResult, SessionError> {
        self.adopt_tokens_for(server_url, tokens, None).await
    }

    /// [`adopt_tokens`](Self::adopt_tokens), refusing (before anything is
    /// stored) when the token's account is not `expected_user_id`.
    pub async fn adopt_tokens_for(
        &self,
        server_url: &str,
        tokens: TokenResponse,
        expected_user_id: Option<&str>,
    ) -> Result<AuthResult, SessionError> {
        let adopted = self
            .adopt_tokens_checked(server_url, tokens, expected_user_id, || true)
            .await?;
        adopted.ok_or_else(|| SessionError::InvalidRequest("SIGN_IN_ABANDONED".to_string()))
    }

    /// [`Self::adopt_tokens`], but only while `wanted()` holds: it is checked
    /// before the profile is fetched and again under the token lock, right
    /// before the session is installed. An unwanted pair is ended on the
    /// server and `Ok(None)` returned (the current session is untouched).
    pub async fn adopt_tokens_if(
        &self,
        server_url: &str,
        tokens: TokenResponse,
        wanted: impl Fn() -> bool,
    ) -> Result<Option<AuthResult>, SessionError> {
        self.adopt_tokens_checked(server_url, tokens, None, wanted)
            .await
    }

    /// The shared adoption: the account check of [`Self::adopt_tokens_for`]
    /// and the `wanted()` checks of [`Self::adopt_tokens_if`].
    async fn adopt_tokens_checked(
        &self,
        server_url: &str,
        tokens: TokenResponse,
        expected_user_id: Option<&str>,
        wanted: impl Fn() -> bool,
    ) -> Result<Option<AuthResult>, SessionError> {
        let base = normalize_server_url(server_url)?;
        if !wanted() {
            self.end_unwanted(&base, &tokens).await;
            return Ok(None);
        }
        // A restore still running gives way to what the person started.
        let _waiting = self.sign_in_waiting();
        // A sign-in or sign-out that lands while the profile loads wins: this
        // pair is ended instead of replacing it (Argon review, part 8 #2).
        let generation = self.generation();
        let user = match self.fetch_me(&base, &tokens.access_token).await {
            Ok(user) => user,
            Err(e) => {
                self.end_unwanted(&base, &tokens).await;
                return Err(e);
            }
        };
        if let Some(expected) = expected_user_id {
            if user.get("id").and_then(Value::as_str) != Some(expected) {
                // Another account's session is never kept, nor left running.
                self.end_unwanted(&base, &tokens).await;
                return Err(SessionError::InvalidRequest("ACCOUNT_MISMATCH".to_string()));
            }
        }
        let legacy_user = match parse_user(&user) {
            Ok(u) => u,
            Err(e) => {
                self.end_unwanted(&base, &tokens).await;
                return Err(e);
            }
        };
        let guard = self.lock().await;
        if !wanted() || self.generation() != generation {
            drop(guard);
            self.end_unwanted(&base, &tokens).await;
            return Ok(None);
        }
        let previous = self
            .snapshot()
            .filter(|old| old.refresh_token != tokens.refresh_token);
        let session = Session::from_tokens(&base, &tokens, Some(user.clone()));
        // Entries go while the lock is held: a sign-in at the old server that
        // follows keeps the one it stores.
        let ending = previous.map_or_else(
            || {
                self.take_unrestored(&tokens.refresh_token)
                    .map(Ending::Stored)
            },
            |old| {
                if old.server_url != base {
                    self.clear_stored(&old.server_url);
                }
                Some(Ending::Known(old))
            },
        );
        let persisted = self.inner.persist(&session);
        // The sign-in result tells the webview.
        self.not_remembered.store(!persisted, Ordering::SeqCst);
        self.set_session(Some(session), true);
        let session_generation = self.generation();
        {
            let mut auth = self.legacy.write().await;
            auth.server_url = Some(base.clone());
            auth.access_token = Some(tokens.access_token);
            auth.user = Some(legacy_user);
        }
        // An account signed in: no registration waits for its first method.
        self.forget_ticket();
        drop(guard);
        info!("Signed in");
        if let Some(ending) = ending {
            self.inner.end_in_background(ending);
        }
        Ok(Some(AuthResult {
            user,
            setup_required: tokens.setup_required,
            persisted,
            session_generation,
        }))
    }

    /// Take the stored login of another session out of the store: one that was
    /// never restored (its server did not answer at the start, and the person
    /// signed in elsewhere or with another account). `None` while a session is
    /// live, whose entry is its own. Caller holds the token lock.
    fn take_unrestored(&self, new_refresh_token: &str) -> Option<StoredSession> {
        if self.snapshot().is_some() {
            return None;
        }
        match self.store.load() {
            Ok(stored) => {
                let stored = stored.filter(|s| s.refresh_token != new_refresh_token)?;
                self.clear_stored(&stored.server_url);
                Some(stored)
            }
            Err(e) => {
                warn!(error = %e, "Could not read the stored login from the OS keyring");
                self.leftovers().unread = true;
                None
            }
        }
    }

    /// End a session nobody takes over (its sign-in was abandoned meanwhile).
    async fn end_unwanted(&self, base: &str, tokens: &TokenResponse) {
        info!("Ending a session whose sign-in was cancelled meanwhile");
        self.end_on_server(base, &tokens.access_token, &tokens.refresh_token)
            .await;
    }

    async fn fetch_me(&self, base: &str, access_token: &str) -> Result<Value, SessionError> {
        let response = self
            .http
            .get(format!("{base}/auth/me"))
            .bearer_auth(access_token)
            .send()
            .await
            .map_err(|e| network(&e))?;
        let status = response.status().as_u16();
        if !response.status().is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(server_error(status, &text));
        }
        response
            .json()
            .await
            .map_err(|e| invalid_response(status, &e))
    }

    /// Get a new access token. Single-flight: a caller that waited while
    /// another refresh (or a sign-in) replaced the token gets that token
    /// without a second server call.
    pub async fn refresh(&self) -> Result<AuthInfo, SessionError> {
        let seen = self.snapshot().map(|s| s.access_token);
        let guard = self.lock().await;
        let current = self.snapshot().ok_or(SessionError::Expired)?;
        if seen.as_deref() != Some(current.access_token.as_str()) {
            return Ok(current.auth_info());
        }
        self.refresh_locked(&guard, current).await
    }

    /// Rotate the tokens of a signed-in session. Caller holds `refresh_lock`.
    async fn refresh_locked(
        &self,
        lock: &LockGuard<'_>,
        current: Session,
    ) -> Result<AuthInfo, SessionError> {
        self.rotate_on_task(lock, current, Rotation::Refresh)
            .await
            .map(|session| session.auth_info())
    }

    /// Rotate the tokens of `current` on a task of its own. Caller holds
    /// `refresh_lock`.
    ///
    /// The server revokes the old refresh token as soon as it answers, so
    /// dropping the caller (aborted WebSocket loop, cancelled command, a
    /// restore that timed out) must not lose the new token: the task finishes
    /// and commits regardless, holding `rotation` until it is done, which
    /// [`Self::lock`] waits for.
    async fn rotate_on_task(
        &self,
        _lock: &LockGuard<'_>,
        current: Session,
        kind: Rotation,
    ) -> Result<Session, SessionError> {
        let rotation = self
            .rotation
            .clone()
            .try_lock_owned()
            .map_err(|_| SessionError::Network("token rotation already running".into()))?;
        let inner = self.inner.clone();
        tokio::spawn(async move {
            let _rotation = rotation;
            inner.rotate(current, kind).await
        })
        .await
        .unwrap_or_else(|e| Err(SessionError::Network(format!("token rotation failed: {e}"))))
    }

    /// The person chose to sign in instead of waiting for the restore: one
    /// that is still running installs nothing. If its server answers after all,
    /// the session is ended there and its entry removed; without an answer the
    /// stored login stays until a sign-in replaces it. A session that was
    /// restored and only waits for its profile goes at once, here and (in the
    /// background) at its server.
    pub async fn abandon_restore(&self) {
        {
            let mut gate = self.restore_gate();
            gate.abandoned += 1;
            // Only a restored session can be without a profile.
            let Some(session) = self.snapshot().filter(|s| s.user.is_none()) else {
                return;
            };
            self.clear_stored(&session.server_url);
            // A sign-in that has its tokens compares the generation before it
            // installs them: this must not look like a newer session to it.
            self.set_session(None, gate.sign_ins == 0);
            drop(gate);
            info!("Ending a restored session that was given up");
            self.inner.end_in_background(Ending::Known(session));
        }
        let mut auth = self.legacy.write().await;
        if self.snapshot().is_none() {
            auth.access_token = None;
            auth.user = None;
        }
    }

    /// Restore the session on app start from the stored refresh token.
    pub async fn restore(&self) -> SessionRestoreResult {
        self.restore_within(RESTORE_TIMEOUT).await
    }

    /// [`Self::restore`] with an explicit wait for the server's answer. A
    /// rotation that outlives the wait still commits (see
    /// [`Self::rotate_on_task`]); the next restore finds the session.
    async fn restore_within(&self, server_timeout: Duration) -> SessionRestoreResult {
        let started = self.restore_gate().abandoned;
        let (session, generation) = {
            let guard = self.lock().await;
            if let Some(existing) = self.snapshot() {
                (existing, self.generation())
            } else {
                let given_up = {
                    let gate = self.restore_gate();
                    gate.abandoned != started || gate.sign_ins > 0
                };
                if given_up {
                    return SessionRestoreResult::empty(None);
                }
                self.drop_expired_ticket();
                let stored = match self.store.load() {
                    Ok(Some(stored)) => stored,
                    Ok(None) => return SessionRestoreResult::empty(None),
                    Err(e) => {
                        // Not "nobody is signed in": there may be a login.
                        warn!(error = %e, "Could not read the stored login from the OS keyring");
                        return SessionRestoreResult::empty(Some("keyring_unavailable"));
                    }
                };
                let Ok(base) = normalize_server_url(&stored.server_url) else {
                    warn!("The stored login names a server without https; sign in again");
                    self.clear_stored(&stored.server_url);
                    return SessionRestoreResult::empty(Some("session_expired"));
                };
                info!("Restoring session");
                let rotated = tokio::time::timeout(
                    server_timeout,
                    self.rotate_on_task(
                        &guard,
                        Session::from_stored(&stored, base),
                        Rotation::Restore {
                            started,
                            entry: stored.server_url,
                        },
                    ),
                )
                .await;
                let session = match rotated {
                    Ok(Ok(session)) => session,
                    Ok(Err(SessionError::Expired)) => {
                        return SessionRestoreResult::empty(Some("session_expired"));
                    }
                    Ok(Err(SessionError::RestoreAbandoned)) => {
                        return SessionRestoreResult::empty(None);
                    }
                    Ok(Err(e)) => {
                        warn!(error = %e, "Session restore failed; keeping the stored login");
                        return SessionRestoreResult::empty(Some("network_error"));
                    }
                    Err(_) => {
                        warn!("Session restore timed out; a late answer is still committed");
                        return SessionRestoreResult::empty(Some("network_error"));
                    }
                };
                (session, self.generation())
            }
        };

        if let Some(user) = session.user {
            return SessionRestoreResult {
                user: Some(user),
                error_reason: None,
            };
        }

        // Tokens are valid but the profile is still missing.
        let user = match self
            .fetch_me(&session.server_url, &session.access_token)
            .await
        {
            Ok(user) => user,
            Err(e) => {
                warn!(error = %e, "Could not load the profile during session restore");
                return SessionRestoreResult::empty(Some("network_error"));
            }
        };
        let legacy_user = match parse_user(&user) {
            Ok(u) => u,
            Err(e) => {
                warn!(error = %e, "Unexpected profile response during session restore");
                return SessionRestoreResult::empty(Some("network_error"));
            }
        };
        // Sign-in or sign-out may have happened while the profile loaded:
        // only commit it to the session it was fetched for.
        let _guard = self.lock().await;
        if self.generation() != generation {
            info!("Session changed during restore; dropping the restored profile");
            return match self.snapshot() {
                Some(current) if current.user.is_some() => SessionRestoreResult {
                    user: current.user,
                    error_reason: None,
                },
                _ => SessionRestoreResult::empty(None),
            };
        }
        {
            // Under the gate: from here on the session has a profile and stays.
            let gate = self.restore_gate();
            let mut session = self.session.write().unwrap_or_else(PoisonError::into_inner);
            match session.as_mut() {
                Some(current) if gate.abandoned == started => current.user = Some(user.clone()),
                _ => {
                    info!("The restore was given up; dropping the restored profile");
                    return SessionRestoreResult::empty(None);
                }
            }
        }
        self.legacy.write().await.user = Some(legacy_user);
        info!("Session restored");
        SessionRestoreResult {
            user: Some(user),
            error_reason: None,
        }
    }

    /// Sign out: revoke the refresh token on the server (best effort), forget
    /// it locally.
    /// Sign out only if the session installed at `generation` is still the
    /// current one. A sign-in result the webview no longer wants is ended
    /// this way, never a newer session that replaced it (which already ended
    /// the old one, `adopt_tokens`). `true` if it signed out.
    pub async fn logout_if_current(&self, generation: u64) -> Result<bool, SessionError> {
        self.logout_matching(Some(generation)).await
    }

    pub async fn logout(&self) -> Result<(), SessionError> {
        self.logout_matching(None).await.map(|_| ())
    }

    /// Sign out (under the token lock, so the check and the sign-out see the
    /// same session); with `Some(generation)` only that session.
    async fn logout_matching(&self, generation: Option<u64>) -> Result<bool, SessionError> {
        let guard = self.lock().await;
        if let Some(g) = generation {
            if g != self.generation() || self.snapshot().is_none() {
                return Ok(false);
            }
        }
        if let Some(session) = self.snapshot() {
            let result = self
                .http
                .post(format!("{}/auth/logout", session.server_url))
                .bearer_auth(&session.access_token)
                .json(&json!({ "refresh_token": session.refresh_token }))
                .send()
                .await;
            match result {
                Ok(r) if r.status().is_success() => {}
                Ok(r) => warn!(status = r.status().as_u16(), "Server-side logout failed"),
                Err(e) => warn!(error = %e, "Server-side logout failed"),
            }
            self.end_session(&guard, &session.server_url).await;
            if let Err(e) = self.inner.remove_leftovers(None) {
                warn!(error = %e, "Could not read the stored login from the OS keyring");
            }
        } else {
            match self.store.load() {
                Ok(Some(stored)) => self.end_session(&guard, &stored.server_url).await,
                Ok(None) => self.set_session(None, true),
                Err(e) => warn!(error = %e, "Could not read the stored login from the OS keyring"),
            }
        }
        info!("Signed out");
        Ok(true)
    }

    /// Session-management requests that need the refresh token as
    /// `X-Refresh-Token`. Only the allowlisted method/path pairs are sent;
    /// anything else fails without a request.
    pub async fn session_request(
        &self,
        method: &str,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, SessionError> {
        let verb = allowed_session_request(method, path).ok_or_else(|| {
            SessionError::InvalidRequest(format!("Request not allowed: {method} {path}"))
        })?;
        // Hold the rotation lock for the whole request: the server identifies
        // the current session by the refresh token sent here, so a rotation
        // in between would make e.g. "revoke all other sessions" revoke this
        // one too.
        let guard = self.lock().await;
        let mut retried = false;
        loop {
            let session = self.snapshot().ok_or(SessionError::Expired)?;
            let mut request = self
                .http
                .request(verb.clone(), format!("{}{path}", session.server_url))
                .bearer_auth(&session.access_token)
                .header("X-Refresh-Token", &session.refresh_token);
            if let Some(body) = &body {
                request = request.json(body);
            }
            let response = request.send().await.map_err(|e| network(&e))?;
            let status = response.status().as_u16();
            if status == 401 && !retried {
                retried = true;
                self.refresh_locked(&guard, session).await?;
                continue;
            }
            if !(200..300).contains(&status) {
                // Bare code with `Retry-After` and its fields (STEP_UP_REQUIRED,
                // PASSWORD_REJECTED {reason}, TOO_MANY_ATTEMPTS:<secs>).
                return Err(attempts::code_error(response).await);
            }
            let text = response.text().await.map_err(|e| network(&e))?;
            if text.trim().is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_str(&text).map_err(|e| invalid_response(status, &e));
        }
    }
}

// ============================================================================
// Refresh scheduler
// ============================================================================

/// Timer settings for the refresh scheduler.
#[derive(Debug, Clone)]
pub struct SchedulerTiming {
    /// Refresh this long before the access token expires.
    pub lead: Duration,
    /// Never wake more often than this.
    pub min_delay: Duration,
    /// Wait after a transient failure (offline, 5xx). Short, so a refresh
    /// whose answer was lost is repeated while the server still repeats it.
    pub retry_delay: Duration,
    /// After this many failures in a row, wait `slow_retry_delay` instead.
    pub quick_retries: u32,
    /// Wait between attempts once the server has been away for a while.
    pub slow_retry_delay: Duration,
    /// Re-check at least this often. Monotonic timers stop during system
    /// sleep, so long sleeps would miss the expiry after a wake-up.
    pub max_sleep: Duration,
}

impl Default for SchedulerTiming {
    fn default() -> Self {
        Self {
            lead: Duration::from_mins(1),
            min_delay: Duration::from_secs(5),
            retry_delay: Duration::from_secs(5),
            quick_retries: 20,
            slow_retry_delay: Duration::from_secs(30),
            max_sleep: Duration::from_mins(1),
        }
    }
}

/// How long to sleep before the next check, or `None` to refresh now.
/// `hold_until_ms` delays the next attempt after a refresh (min delay) or a
/// transient failure (retry delay).
pub fn next_wake(
    expires_at_ms: u64,
    hold_until_ms: Option<u64>,
    now_ms: u64,
    timing: &SchedulerTiming,
) -> Option<Duration> {
    let lead_ms = u64::try_from(timing.lead.as_millis()).unwrap_or(u64::MAX);
    let due = expires_at_ms
        .saturating_sub(lead_ms)
        .max(hold_until_ms.unwrap_or(0));
    (due > now_ms)
        .then(|| Duration::from_millis(due - now_ms).clamp(timing.min_delay, timing.max_sleep))
}

fn add_ms(now: u64, d: Duration) -> u64 {
    now.saturating_add(u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Keep the access token fresh while signed in. Only a rejected refresh
/// token (`Expired`) ends the session; network errors and 5xx keep the stored
/// token and retry after `retry_delay` (later `slow_retry_delay`). Results reach the webview
/// through [`SessionManager::subscribe`], like refreshes from any other path.
pub async fn run_refresh_loop(mgr: Arc<SessionManager>, timing: SchedulerTiming) {
    let mut hold_until: Option<u64> = None;
    let mut failures: u32 = 0;
    loop {
        let Some(info) = mgr.auth_info() else {
            hold_until = None;
            failures = 0;
            mgr.changed.notified().await;
            continue;
        };
        let due_ms = if mgr.refresh_owed.load(Ordering::SeqCst) {
            0
        } else {
            info.expires_at_ms
        };
        if let Some(wait) = next_wake(due_ms, hold_until, now_ms(), &timing) {
            tokio::select! {
                () = tokio::time::sleep(wait) => {}
                () = mgr.changed.notified() => {}
            }
            continue;
        }
        match mgr.refresh().await {
            Ok(_) => {
                failures = 0;
                hold_until = Some(add_ms(now_ms(), timing.min_delay));
            }
            Err(SessionError::Expired) => hold_until = None,
            Err(e) => {
                warn!(error = %e, "Token refresh failed; keeping the session and retrying");
                failures = failures.saturating_add(1);
                let delay = if failures <= timing.quick_retries {
                    timing.retry_delay
                } else {
                    timing.slow_retry_delay
                };
                hold_until = Some(add_ms(now_ms(), delay));
            }
        }
    }
}

/// Start the background refresh for the app and forward every session event
/// to the webview: `auth:token_refreshed` (payload [`AuthInfo`]),
/// `auth:session_expired` (`{reason}`) and `auth:not_remembered` (no payload).
pub fn spawn_refresh_scheduler(app: tauri::AppHandle, mgr: Arc<SessionManager>) {
    use tauri::Emitter;
    let mut events = mgr.subscribe();
    tauri::async_runtime::spawn(async move {
        loop {
            let event = match events.recv().await {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!(skipped = n, "Session events lagged");
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            };
            let result = match event {
                SessionEvent::TokenRefreshed(info) => app.emit("auth:token_refreshed", info),
                SessionEvent::Expired(reason) => {
                    app.emit("auth:session_expired", json!({ "reason": reason }))
                }
                SessionEvent::NotRemembered => app.emit("auth:not_remembered", ()),
            };
            if let Err(e) = result {
                warn!(error = %e, "Could not deliver session event to the webview");
            }
        }
    });
    tauri::async_runtime::spawn(run_refresh_loop(mgr, SchedulerTiming::default()));
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::{json, Value};
    use tokio::sync::RwLock;
    use wiremock::matchers::{body_json, header, header_exists, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::store::MemoryTokenStore;
    use super::*;
    use crate::AuthState;

    fn tokens(access: &str, refresh: &str) -> Value {
        json!({
            "access_token": access,
            "refresh_token": refresh,
            "expires_in": 900,
            "token_type": "Bearer",
            "setup_required": false
        })
    }

    fn me() -> Value {
        json!({
            "id": "0192f0c0-0000-7000-8000-000000000001",
            "username": "alice",
            "display_name": "Alice",
            "email": null,
            "avatar_url": null,
            "status": "online",
            "mfa_enabled": false
        })
    }

    fn manager(store: &Arc<MemoryTokenStore>) -> SessionManager {
        SessionManager::new(
            reqwest::Client::new(),
            store.clone(),
            Arc::new(RwLock::new(AuthState::default())),
        )
    }

    async fn mount_login(server: &MockServer, access: &str, refresh: &str) {
        Mock::given(method("POST"))
            .and(path("/auth/login"))
            .respond_with(ResponseTemplate::new(200).set_body_json(tokens(access, refresh)))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/auth/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(me()))
            .mount(server)
            .await;
    }

    /// Take over the tokens a sign-in returned (collect, TOTP step, passkey).
    async fn sign_in(m: &SessionManager, server: &MockServer, body: Value) -> AuthResult {
        m.adopt_tokens(&server.uri(), serde_json::from_value(body).unwrap())
            .await
            .unwrap()
    }

    async fn logged_in(server: &MockServer, store: &Arc<MemoryTokenStore>) -> SessionManager {
        mount_login(server, "at-1", "rt-1").await;
        let m = manager(store);
        sign_in(&m, server, tokens("at-1", "rt-1")).await;
        m
    }

    #[tokio::test]
    async fn a_transport_error_names_no_url() {
        let m = manager(&Arc::new(MemoryTokenStore::new()));
        let err = m
            .login("http://127.0.0.1:1/secret-path-segment", "alice", "pw")
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.starts_with("Connection failed"), "{text}");
        assert!(!text.contains("secret-path-segment"), "{text}");
    }

    #[tokio::test]
    async fn an_account_mismatch_ends_the_minted_session() {
        // Argon review part 8 #2: another account's session is not left running.
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/auth/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(me()))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/logout"))
            .and(header("authorization", "Bearer at-other"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let m = manager(&Arc::new(MemoryTokenStore::new()));
        let err = m
            .adopt_tokens_for(
                &server.uri(),
                serde_json::from_value(tokens("at-other", "rt-other")).unwrap(),
                Some("0192f0c0-0000-7000-8000-00000000ffff"),
            )
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "ACCOUNT_MISMATCH");
        assert!(m.auth_info().is_none());
    }

    #[tokio::test]
    async fn logout_if_current_never_signs_out_a_newer_session() {
        // Codex review M2: the webview discards an abandoned sign-in by its
        // generation; a session that replaced it stays.
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        mount_login(&server, "at-a", "rt-a").await;
        Mock::given(method("POST"))
            .and(path("/auth/logout"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let m = manager(&store);
        let a = sign_in(&m, &server, tokens("at-a", "rt-a")).await;
        let b = sign_in(&m, &server, tokens("at-b", "rt-b")).await;
        assert_ne!(a.session_generation, b.session_generation);
        assert!(!m.logout_if_current(a.session_generation).await.unwrap());
        assert_eq!(m.auth_info().unwrap().access_token, "at-b");
        assert!(m.logout_if_current(b.session_generation).await.unwrap());
        assert!(m.auth_info().is_none());
    }

    #[tokio::test]
    async fn session_request_keeps_retry_after() {
        // Argon review part 8 #3.
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("DELETE"))
            .and(path("/auth/sessions"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "120")
                    .set_body_json(json!({"error": "TOO_MANY_ATTEMPTS", "message": "x"})),
            )
            .mount(&server)
            .await;
        let err = m
            .session_request("DELETE", "/auth/sessions", None)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "TOO_MANY_ATTEMPTS:120");
    }

    #[tokio::test]
    async fn adopt_tokens_returns_full_user_and_flags() {
        let server = MockServer::start().await;
        let mut body = tokens("at-1", "rt-1");
        body["setup_required"] = json!(true);
        let mut user = me();
        user["is_admin"] = json!(true);
        Mock::given(method("GET"))
            .and(path("/auth/me"))
            .and(header("authorization", "Bearer at-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(user))
            .mount(&server)
            .await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = manager(&store);

        let result = m
            .adopt_tokens(
                &format!("{}/", server.uri()),
                serde_json::from_value(body).unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(result.user["is_admin"], json!(true));
        assert!(result.setup_required);
        assert!(result.persisted);
        let stored = store.get().unwrap();
        assert_eq!(stored.refresh_token, "rt-1");
        assert_eq!(stored.server_url, server.uri());
        let info = m.auth_info().unwrap();
        assert_eq!(info.access_token, "at-1");
        assert_eq!(info.server_url, server.uri());
        // The refresh token is not part of anything the webview receives.
        let serialized =
            serde_json::to_string(&result).unwrap() + &serde_json::to_string(&info).unwrap();
        assert!(!serialized.contains("rt-1"));
        // Legacy commands still read the shared auth state.
        let auth = m.legacy_auth().read().await;
        assert_eq!(auth.access_token.as_deref(), Some("at-1"));
        assert_eq!(auth.user.as_ref().unwrap().username, "alice");
    }

    #[test]
    fn error_code_ignores_case() {
        assert_eq!(
            error_code(r#"{"error":"mfa_required"}"#).as_deref(),
            Some("MFA_REQUIRED")
        );
        assert_eq!(
            error_code(r#"{"error":" MFA_REQUIRED "}"#).as_deref(),
            Some("MFA_REQUIRED")
        );
        assert_eq!(error_code(r#"{"message":"x"}"#), None);
    }

    #[tokio::test]
    async fn oidc_exchange_reports_the_error_code() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/auth/oidc/desktop/exchange"))
            .respond_with(ResponseTemplate::new(400).set_body_json(
                json!({"error": "OIDC_HANDOFF_INVALID", "message": "Sign-in could not be completed."}),
            ))
            .mount(&server)
            .await;
        let store = Arc::new(MemoryTokenStore::new());

        let err = manager(&store)
            .exchange_oidc_code(
                &server.uri(),
                "c-1",
                zeroize::Zeroizing::new("v-1".to_string()),
            )
            .await
            .unwrap_err();

        assert_eq!(err.to_string(), "OIDC_HANDOFF_INVALID");
        assert!(store.get().is_none());
    }

    #[tokio::test]
    async fn refresh_rotates_and_persists() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .and(body_json(json!({"refresh_token": "rt-1"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(tokens("at-2", "rt-2")))
            .expect(1)
            .mount(&server)
            .await;

        let info = m.refresh().await.unwrap();

        assert_eq!(info.access_token, "at-2");
        assert_eq!(m.auth_info().unwrap().access_token, "at-2");
        assert_eq!(store.get().unwrap().refresh_token, "rt-2");
        assert_eq!(
            m.legacy_auth().read().await.access_token.as_deref(),
            Some("at-2")
        );
    }

    #[tokio::test]
    async fn dropped_refresh_caller_still_commits_rotation() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .and(body_json(json!({"refresh_token": "rt-1"})))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(tokens("at-2", "rt-2"))
                    .set_delay(std::time::Duration::from_millis(300)),
            )
            .expect(1)
            .mount(&server)
            .await;

        // The caller gives up while the server is still answering.
        let dropped = tokio::time::timeout(std::time::Duration::from_millis(50), m.refresh()).await;
        assert!(dropped.is_err(), "refresh should still be in flight");

        // Anyone taking the lock next waits for the orphaned rotation.
        let info = m.refresh().await.unwrap();
        assert_eq!(info.access_token, "at-2");
        assert_eq!(m.auth_info().unwrap().access_token, "at-2");
        assert_eq!(store.get().unwrap().refresh_token, "rt-2");
        assert_eq!(
            m.legacy_auth().read().await.access_token.as_deref(),
            Some("at-2")
        );
    }

    #[tokio::test]
    async fn concurrent_refresh_calls_hit_server_once() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(tokens("at-2", "rt-2"))
                    .set_delay(std::time::Duration::from_millis(100)),
            )
            .expect(1)
            .mount(&server)
            .await;

        let (a, b) = tokio::join!(m.refresh(), m.refresh());

        assert_eq!(a.unwrap().access_token, "at-2");
        assert_eq!(b.unwrap().access_token, "at-2");
        assert_eq!(store.get().unwrap().refresh_token, "rt-2");
    }

    #[tokio::test]
    async fn refresh_401_clears_store_and_returns_expired() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let err = m.refresh().await.unwrap_err();

        assert!(matches!(err, SessionError::Expired));
        assert!(store.get().is_none());
        assert!(m.auth_info().is_none());
        assert!(m.legacy_auth().read().await.access_token.is_none());
    }

    #[tokio::test]
    async fn refresh_5xx_keeps_session() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(503))
            .mount(&server)
            .await;

        let err = m.refresh().await.unwrap_err();

        assert!(matches!(err, SessionError::Server(503, _)));
        assert_eq!(store.get().unwrap().refresh_token, "rt-1");
        assert_eq!(m.auth_info().unwrap().access_token, "at-1");
    }

    #[tokio::test]
    async fn restore_without_stored_session_returns_none() {
        let store = Arc::new(MemoryTokenStore::new());

        let result = manager(&store).restore().await;

        assert!(result.user.is_none());
        assert!(result.error_reason.is_none());
    }

    #[tokio::test]
    async fn restore_says_when_the_keyring_cannot_be_read() {
        let store = Arc::new(MemoryTokenStore::with_session("https://a.example", "rt-a"));
        store.set_fail_load(true);

        let result = manager(&store).restore().await;

        assert!(result.user.is_none());
        assert_eq!(result.error_reason.as_deref(), Some("keyring_unavailable"));
        assert!(store.get().is_some());
    }

    #[test]
    fn a_server_needs_https_unless_it_is_this_computer() {
        for ok in [
            "https://chat.example",
            "HTTPS://chat.example/kaiku/",
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
        ] {
            assert!(normalize_server_url(ok).is_ok(), "{ok}");
        }
        for refused in [
            "http://chat.example",
            "http://192.168.1.20:8080",
            "http://localhost.example",
            "http://localhost@chat.example",
            "https://name:word@chat.example",
            "ftp://chat.example",
            "chat.example",
            "",
            // The app itself on Windows.
            "http://tauri.localhost",
            "https://tauri.localhost",
            "https://TAURI.localhost./",
        ] {
            assert!(normalize_server_url(refused).is_err(), "{refused}");
        }
    }

    #[tokio::test]
    async fn restore_asks_for_a_new_sign_in_when_the_server_has_no_https() {
        let store = Arc::new(MemoryTokenStore::with_session("http://192.0.2.1", "rt-a"));

        let result = manager(&store).restore().await;

        assert_eq!(result.error_reason.as_deref(), Some("session_expired"));
        assert!(store.get().is_none());
    }

    #[test]
    fn a_server_address_has_one_spelling() {
        // Keyring entries carry the address: what was usual stays as it is.
        for usual in [
            "https://chat.example",
            "https://chat.example:8443",
            "https://chat.example/kaiku",
            "https://chat.example/a%20b/c",
            "https://xn--mnchen-3ya.example",
            "https://192.0.2.7",
            "https://[2001:db8::1]:8443",
            "http://localhost:8080",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
        ] {
            assert_eq!(normalize_server_url(usual).unwrap(), usual);
        }
        for (typed, spelled) in [
            ("HTTPS://Chat.Example/", "https://chat.example"),
            ("https://chat.example:443", "https://chat.example"),
            // The same table as in `serverAddress.test.ts`.
            ("https://chat.example.", "https://chat.example."),
            (
                "https://chat.example./kaiku/",
                "https://chat.example./kaiku",
            ),
            ("https://chat.example//", "https://chat.example"),
            ("http://localhost:80/", "http://localhost"),
            (
                " https://chat.example/Kaiku// ",
                "https://chat.example/Kaiku",
            ),
        ] {
            assert_eq!(normalize_server_url(typed).unwrap(), spelled, "{typed}");
        }
        for refused in [
            "https://chat.example?x=1",
            "https://chat.example/?",
            "https://chat.example#x",
            "https://chat.example/#",
            "https://@chat.example",
            "https://chat.example\\@other.example",
            "https://chat\t.example",
            "https://chat.example/a\nb",
            "https://chat.example/a\0",
            "https://chat.example/a b",
        ] {
            assert!(normalize_server_url(refused).is_err(), "{refused:?}");
        }
    }

    #[tokio::test]
    async fn a_login_stored_under_another_spelling_is_still_restored() {
        let server = MockServer::start().await;
        let spelled = server.uri().replace("http://", "HTTP://");
        let store = Arc::new(MemoryTokenStore::with_session(&spelled, "rt-old"));
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .and(body_json(json!({"refresh_token": "rt-old"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(tokens("at-2", "rt-2")))
            .mount(&server)
            .await;
        mount_login(&server, "at-3", "rt-3").await;
        let m = manager(&store);

        assert!(m.restore().await.user.is_some());
        assert_eq!(store.get().unwrap().refresh_token, "rt-2");

        // The next sign-in uses the one spelling and leaves no second entry.
        sign_in(&m, &server, tokens("at-3", "rt-3")).await;
        assert_eq!(store.entry(&server.uri()).as_deref(), Some("rt-3"));
        assert_eq!(store.entry(&spelled), None);
    }

    /// A server with a stored login: its refresh token `rt-old` still works.
    async fn mount_old_login(server: &MockServer) {
        mount_slow_old_login(server, Duration::ZERO).await;
    }

    /// The same, but the server takes `delay` to answer the refresh.
    async fn mount_slow_old_login(server: &MockServer, delay: Duration) {
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .and(body_json(json!({"refresh_token": "rt-old"})))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(tokens("at-old", "rt-old-2"))
                    .set_delay(delay),
            )
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/logout"))
            .and(header("authorization", "Bearer at-old"))
            .and(body_json(json!({"refresh_token": "rt-old-2"})))
            .respond_with(ResponseTemplate::new(204))
            .mount(server)
            .await;
    }

    async fn wait_for_logout(server: &MockServer) {
        for _ in 0..200 {
            let requests = server.received_requests().await.unwrap();
            if requests.iter().any(|r| r.url.path() == "/auth/logout") {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the replaced login was not ended");
    }

    #[tokio::test]
    async fn signing_in_elsewhere_ends_a_login_that_was_not_restored() {
        let (old, new) = (MockServer::start().await, MockServer::start().await);
        mount_old_login(&old).await;
        mount_login(&new, "at-1", "rt-1").await;
        let store = Arc::new(MemoryTokenStore::with_session(&old.uri(), "rt-old"));
        let m = manager(&store);

        sign_in(&m, &new, tokens("at-1", "rt-1")).await;
        wait_for_logout(&old).await;

        assert_eq!(store.get().unwrap().server_url, new.uri());
        assert_eq!(store.entry(&old.uri()), None);
        // Each token only ever went to its own server.
        for r in new.received_requests().await.unwrap() {
            assert!(!String::from_utf8_lossy(&r.body).contains("rt-old"));
        }
        for r in old.received_requests().await.unwrap() {
            assert!(!String::from_utf8_lossy(&r.body).contains("rt-1"));
        }
    }

    #[tokio::test]
    async fn signing_in_with_another_account_ends_the_stored_login() {
        let server = MockServer::start().await;
        mount_old_login(&server).await;
        mount_login(&server, "at-1", "rt-1").await;
        let store = Arc::new(MemoryTokenStore::with_session(&server.uri(), "rt-old"));
        let m = manager(&store);

        sign_in(&m, &server, tokens("at-1", "rt-1")).await;
        wait_for_logout(&server).await;

        assert_eq!(store.get().unwrap().refresh_token, "rt-1");
        assert_eq!(m.auth_info().unwrap().access_token, "at-1");
    }

    const SLOW: Duration = Duration::from_millis(400);

    /// Start a restore and return once its refresh is on the way.
    async fn restore_under_way(
        m: &Arc<SessionManager>,
        server: &MockServer,
    ) -> tokio::task::JoinHandle<SessionRestoreResult> {
        let restoring = m.clone();
        let task = tokio::spawn(async move { restoring.restore().await });
        for _ in 0..200 {
            if !server.received_requests().await.unwrap().is_empty() {
                return task;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the restore sent nothing");
    }

    #[tokio::test]
    async fn a_sign_in_wins_over_a_restore_that_answers_late() {
        for abandoned in [true, false] {
            let (old, new) = (MockServer::start().await, MockServer::start().await);
            mount_slow_old_login(&old, SLOW).await;
            mount_login(&new, "at-1", "rt-1").await;
            let store = Arc::new(MemoryTokenStore::with_session(&old.uri(), "rt-old"));
            let m = Arc::new(manager(&store));
            let restoring = restore_under_way(&m, &old).await;

            if abandoned {
                m.abandon_restore().await;
            }
            sign_in(&m, &new, tokens("at-1", "rt-1")).await;

            restoring.await.unwrap();
            assert_eq!(m.auth_info().unwrap().access_token, "at-1");
            assert_eq!(m.auth_info().unwrap().server_url, new.uri());
            assert_eq!(store.get().unwrap().refresh_token, "rt-1");
            assert_eq!(store.entry(&old.uri()), None);
            wait_for_logout(&old).await;
            assert_eq!(m.auth_info().unwrap().access_token, "at-1");
        }
    }

    #[tokio::test]
    async fn a_sign_in_at_the_same_server_wins_over_a_late_restore() {
        let server = MockServer::start().await;
        mount_slow_old_login(&server, SLOW).await;
        mount_login(&server, "at-1", "rt-1").await;
        let store = Arc::new(MemoryTokenStore::with_session(&server.uri(), "rt-old"));
        let m = Arc::new(manager(&store));
        let restoring = restore_under_way(&m, &server).await;

        m.abandon_restore().await;
        sign_in(&m, &server, tokens("at-1", "rt-1")).await;
        restoring.await.unwrap();
        wait_for_logout(&server).await;

        assert_eq!(m.auth_info().unwrap().access_token, "at-1");
        assert_eq!(store.get().unwrap().refresh_token, "rt-1");
    }

    #[tokio::test]
    async fn an_abandoned_restore_signs_nobody_in() {
        let server = MockServer::start().await;
        mount_slow_old_login(&server, SLOW).await;
        let store = Arc::new(MemoryTokenStore::with_session(&server.uri(), "rt-old"));
        let m = Arc::new(manager(&store));
        let restoring = restore_under_way(&m, &server).await;

        m.abandon_restore().await;
        let result = restoring.await.unwrap();

        assert!(result.user.is_none());
        assert_eq!(result.error_reason, None);
        assert!(m.auth_info().is_none());
        assert!(store.get().is_none());
        wait_for_logout(&server).await;
    }

    #[tokio::test]
    async fn an_abandoned_restore_without_an_answer_keeps_the_stored_login() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(503).set_delay(Duration::from_millis(100)))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        mount_old_login(&server).await;
        mount_login(&server, "at-old", "rt-old-2").await;
        let store = Arc::new(MemoryTokenStore::with_session(&server.uri(), "rt-old"));
        let m = Arc::new(manager(&store));
        let restoring = restore_under_way(&m, &server).await;
        m.abandon_restore().await;
        restoring.await.unwrap();
        assert_eq!(store.get().unwrap().refresh_token, "rt-old");

        // A restore started afterwards counts again.
        assert!(m.restore().await.user.is_some());
        assert_eq!(m.auth_info().unwrap().access_token, "at-old");
    }

    /// A restore that got its session but not its profile: the server answers
    /// `/auth/me` with 503 after `delay`.
    async fn mount_login_without_profile(server: &MockServer, delay: Duration) {
        mount_old_login(server).await;
        Mock::given(method("GET"))
            .and(path("/auth/me"))
            .and(header("authorization", "Bearer at-old"))
            .respond_with(ResponseTemplate::new(503).set_delay(delay))
            .with_priority(1)
            .mount(server)
            .await;
    }

    async fn wait_until_requested(server: &MockServer, wanted: &str) {
        for _ in 0..200 {
            let requests = server.received_requests().await.unwrap();
            if requests.iter().any(|r| r.url.path() == wanted) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("no request to {wanted}");
    }

    #[tokio::test]
    async fn giving_up_a_restore_that_lacks_its_profile_leaves_nothing() {
        let server = MockServer::start().await;
        mount_login_without_profile(&server, Duration::ZERO).await;
        let store = Arc::new(MemoryTokenStore::with_session(&server.uri(), "rt-old"));
        let m = manager(&store);
        let result = m.restore().await;
        assert_eq!(result.error_reason.as_deref(), Some("network_error"));
        assert!(m.auth_info().is_some());

        m.abandon_restore().await;

        assert!(m.auth_info().is_none());
        assert!(store.get().is_none());
        assert!(m.legacy_auth().read().await.access_token.is_none());
        wait_for_logout(&server).await;
    }

    #[tokio::test]
    async fn a_profile_that_arrives_after_the_restore_was_given_up_is_dropped() {
        for sign_in_waits in [false, true] {
            let server = MockServer::start().await;
            mount_old_login(&server).await;
            Mock::given(method("GET"))
                .and(path("/auth/me"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(me())
                        .set_delay(SLOW),
                )
                .mount(&server)
                .await;
            let store = Arc::new(MemoryTokenStore::with_session(&server.uri(), "rt-old"));
            let m = Arc::new(manager(&store));
            let restoring = restore_under_way(&m, &server).await;
            wait_until_requested(&server, "/auth/me").await;

            let waiting = sign_in_waits.then(|| m.sign_in_waiting());
            m.abandon_restore().await;
            let result = restoring.await.unwrap();
            drop(waiting);

            assert!(result.user.is_none());
            assert_eq!(result.error_reason, None);
            assert!(m.auth_info().is_none());
            assert!(store.get().is_none());
            assert!(m.legacy_auth().read().await.user.is_none());
            wait_for_logout(&server).await;
        }
    }

    #[tokio::test]
    async fn a_renewal_does_not_bring_a_given_up_restore_back() {
        for status in [200, 401] {
            let server = MockServer::start().await;
            mount_login_without_profile(&server, Duration::ZERO).await;
            Mock::given(method("POST"))
                .and(path("/auth/refresh"))
                .and(body_json(json!({"refresh_token": "rt-old-2"})))
                .respond_with(
                    ResponseTemplate::new(status)
                        .set_body_json(tokens("at-3", "rt-3"))
                        .set_delay(SLOW),
                )
                .expect(1)
                .mount(&server)
                .await;
            let store = Arc::new(MemoryTokenStore::with_session(&server.uri(), "rt-old"));
            let m = Arc::new(manager(&store));
            m.restore().await;
            let mut events = m.subscribe();
            let renewing = {
                let m = m.clone();
                tokio::spawn(async move { m.refresh().await })
            };
            tokio::time::sleep(SLOW / 4).await;

            m.abandon_restore().await;

            assert!(matches!(
                renewing.await.unwrap(),
                Err(SessionError::RestoreAbandoned)
            ));
            assert!(m.auth_info().is_none());
            assert!(store.get().is_none());
            assert!(m.legacy_auth().read().await.access_token.is_none());
            assert!(events.try_recv().is_err(), "the webview heard of it");
        }
    }

    #[tokio::test]
    async fn giving_up_a_restore_does_not_cost_a_sign_in_on_its_way() {
        let (old, new) = (MockServer::start().await, MockServer::start().await);
        mount_login_without_profile(&old, Duration::ZERO).await;
        Mock::given(method("GET"))
            .and(path("/auth/me"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(me())
                    .set_delay(SLOW),
            )
            .mount(&new)
            .await;
        let store = Arc::new(MemoryTokenStore::with_session(&old.uri(), "rt-old"));
        let m = Arc::new(manager(&store));
        m.restore().await;
        let signing_in = {
            let (m, base) = (m.clone(), new.uri());
            let pair = serde_json::from_value(tokens("at-1", "rt-1")).unwrap();
            tokio::spawn(async move { m.adopt_tokens(&base, pair).await })
        };
        wait_until_requested(&new, "/auth/me").await;

        m.abandon_restore().await;

        signing_in.await.unwrap().unwrap();
        assert_eq!(m.auth_info().unwrap().access_token, "at-1");
        assert_eq!(store.get().unwrap().refresh_token, "rt-1");
        wait_for_logout(&old).await;
    }

    #[tokio::test]
    async fn giving_up_a_restore_spares_a_session_with_a_profile() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        m.abandon_restore().await;
        assert_eq!(m.auth_info().unwrap().access_token, "at-1");
        assert_eq!(store.get().unwrap().refresh_token, "rt-1");
    }

    #[tokio::test]
    async fn a_login_stored_with_a_trailing_slash_moves_to_the_one_spelling() {
        let server = MockServer::start().await;
        let spelled = format!("{}/", server.uri());
        mount_old_login(&server).await;
        mount_login(&server, "at-old", "rt-old-2").await;
        let store = Arc::new(MemoryTokenStore::with_session(&spelled, "rt-old"));
        let m = manager(&store);

        assert!(m.restore().await.user.is_some());

        assert_eq!(m.auth_info().unwrap().server_url, server.uri());
        assert_eq!(store.get().unwrap().server_url, server.uri());
        assert_eq!(store.get().unwrap().refresh_token, "rt-old-2");
        assert_eq!(store.entry(&spelled), None);
        for r in server.received_requests().await.unwrap() {
            assert!(!r.url.path().contains("//"), "{}", r.url);
        }
    }

    #[tokio::test]
    async fn a_refused_login_goes_under_the_spelling_it_was_stored_with() {
        let server = MockServer::start().await;
        let spelled = format!("{}/", server.uri());
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;
        let store = Arc::new(MemoryTokenStore::with_session(&spelled, "rt-old"));

        let result = manager(&store).restore().await;

        assert_eq!(result.error_reason.as_deref(), Some("session_expired"));
        assert_eq!(store.entry(&spelled), None);
    }

    #[tokio::test]
    async fn ending_the_old_session_does_not_hold_up_the_new_one() {
        let (old, new) = (MockServer::start().await, MockServer::start().await);
        mount_login(&old, "at-1", "rt-1").await;
        mount_login(&new, "at-2", "rt-2").await;
        Mock::given(method("POST"))
            .and(path("/auth/logout"))
            .respond_with(ResponseTemplate::new(204).set_delay(Duration::from_secs(5)))
            .mount(&old)
            .await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = manager(&store);
        sign_in(&m, &old, tokens("at-1", "rt-1")).await;

        let before = std::time::Instant::now();
        sign_in(&m, &new, tokens("at-2", "rt-2")).await;
        assert_eq!(store.entry(&old.uri()), None);
        // Back at the old server while it still ends the first session.
        wait_for_logout(&old).await;
        sign_in(&m, &old, tokens("at-3", "rt-3")).await;
        assert!(before.elapsed() < Duration::from_secs(4), "it waited");

        assert_eq!(store.get().unwrap().refresh_token, "rt-3");
        assert_eq!(store.entry(&new.uri()), None);
    }

    #[tokio::test]
    async fn an_entry_a_locked_keyring_kept_goes_with_the_next_write() {
        let (old, new) = (MockServer::start().await, MockServer::start().await);
        mount_old_login(&old).await;
        mount_login(&new, "at-1", "rt-1").await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(tokens("at-2", "rt-2")))
            .mount(&new)
            .await;
        let store = Arc::new(MemoryTokenStore::with_session(&old.uri(), "rt-old"));
        let locked = |on: bool| {
            store.set_fail_load(on);
            store.set_fail_save(on);
            store.set_fail_clear(on);
        };
        locked(true);
        let m = manager(&store);
        assert_eq!(
            m.restore().await.error_reason.as_deref(),
            Some("keyring_unavailable")
        );
        assert!(!sign_in(&m, &new, tokens("at-1", "rt-1")).await.persisted);
        assert!(store.entry(&old.uri()).is_some());

        locked(false);
        m.refresh().await.unwrap();

        assert_eq!(store.entry(&old.uri()), None);
        assert_eq!(store.get().unwrap().refresh_token, "rt-2");
        wait_for_logout(&old).await;
    }

    #[tokio::test]
    async fn an_old_entry_that_could_not_be_removed_goes_with_the_next_write() {
        let (old, new) = (MockServer::start().await, MockServer::start().await);
        mount_login(&old, "at-1", "rt-1").await;
        mount_login(&new, "at-2", "rt-2").await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = manager(&store);
        sign_in(&m, &old, tokens("at-1", "rt-1")).await;
        store.set_fail_clear(true);
        sign_in(&m, &new, tokens("at-2", "rt-2")).await;
        assert!(store.entry(&old.uri()).is_some());

        store.set_fail_clear(false);
        sign_in(&m, &new, tokens("at-3", "rt-3")).await;

        assert_eq!(store.entry(&old.uri()), None);
        assert_eq!(store.get().unwrap().refresh_token, "rt-3");
    }

    #[tokio::test]
    async fn signing_out_also_removes_a_login_that_could_not_be_read() {
        let (old, new) = (MockServer::start().await, MockServer::start().await);
        mount_login(&new, "at-1", "rt-1").await;
        let store = Arc::new(MemoryTokenStore::with_session(&old.uri(), "rt-old"));
        store.set_fail_load(true);
        let m = manager(&store);
        sign_in(&m, &new, tokens("at-1", "rt-1")).await;
        store.set_fail_load(false);

        m.logout().await.unwrap();

        assert!(store.get().is_none());
        assert_eq!(store.entry(&old.uri()), None);
    }

    #[tokio::test]
    async fn a_renewed_login_that_cannot_be_stored_leaves_no_old_entry() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(tokens("at-2", "rt-2")))
            .mount(&server)
            .await;
        let mut events = m.subscribe();
        store.set_fail_save(true);

        m.refresh().await.unwrap();
        m.refresh().await.unwrap();

        assert!(store.get().is_none());
        assert!(m.auth_info().is_some());
        let mut hints = 0;
        while let Ok(event) = events.try_recv() {
            hints += usize::from(matches!(event, SessionEvent::NotRemembered));
        }
        assert_eq!(hints, 1, "said once, not at every renewal");
    }

    #[tokio::test]
    async fn restore_uses_stored_token() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::with_session(&server.uri(), "rt-old"));
        let body = tokens("at-2", "rt-2");
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .and(body_json(json!({"refresh_token": "rt-old"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/auth/me"))
            .and(header("authorization", "Bearer at-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(me()))
            .mount(&server)
            .await;
        let m = manager(&store);

        let result = m.restore().await;

        assert_eq!(result.user.unwrap()["username"], json!("alice"));
        assert!(result.error_reason.is_none());
        assert_eq!(store.get().unwrap().refresh_token, "rt-2");
        assert_eq!(m.auth_info().unwrap().access_token, "at-2");
    }

    #[test]
    fn restore_timeout_tolerates_a_slow_start() {
        // A short timeout dropped users on the login screen on a slow start
        // and could abandon a refresh the server was already rotating.
        assert!(RESTORE_TIMEOUT >= Duration::from_secs(15));
    }

    #[tokio::test]
    async fn restore_timed_out_rotation_still_commits() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::with_session(&server.uri(), "rt-old"));
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .and(body_json(json!({"refresh_token": "rt-old"})))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(tokens("at-2", "rt-2"))
                    .set_delay(std::time::Duration::from_millis(300)),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/auth/me"))
            .and(header("authorization", "Bearer at-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(me()))
            .mount(&server)
            .await;
        let m = manager(&store);

        // The caller gives up while the server is already rotating: the old
        // refresh token is revoked the moment the server answers.
        let first = m.restore_within(Duration::from_millis(50)).await;
        assert!(first.user.is_none());
        assert_eq!(first.error_reason.as_deref(), Some("network_error"));

        // The retry waits for the orphaned rotation and finds the new session
        // instead of sending the revoked token again (`.expect(1)`).
        let second = m.restore().await;
        assert_eq!(second.user.unwrap()["username"], json!("alice"));
        assert_eq!(store.get().unwrap().refresh_token, "rt-2");
        assert_eq!(m.auth_info().unwrap().access_token, "at-2");
        let auth = m.legacy_auth().read().await;
        assert_eq!(auth.access_token.as_deref(), Some("at-2"));
        assert_eq!(auth.server_url.as_deref(), Some(server.uri().as_str()));
    }

    #[tokio::test]
    async fn restore_network_error_keeps_stored_token() {
        // Nothing listens on the discard port: connection refused.
        let store = Arc::new(MemoryTokenStore::with_session(
            "http://127.0.0.1:9",
            "rt-old",
        ));

        let result = manager(&store).restore().await;

        assert!(result.user.is_none());
        assert_eq!(result.error_reason.as_deref(), Some("network_error"));
        assert_eq!(
            store.get(),
            Some(StoredSession {
                server_url: "http://127.0.0.1:9".into(),
                refresh_token: "rt-old".into(),
            })
        );
    }

    #[tokio::test]
    async fn restore_rejected_token_reports_session_expired() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::with_session(&server.uri(), "rt-old"));
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let result = manager(&store).restore().await;

        assert!(result.user.is_none());
        assert_eq!(result.error_reason.as_deref(), Some("session_expired"));
        assert!(store.get().is_none());
    }

    #[tokio::test]
    async fn session_request_reports_the_bare_code_with_fields() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/me/password"))
            .respond_with(ResponseTemplate::new(400).set_body_json(
                json!({"error": "PASSWORD_REJECTED", "message": "Too common", "reason": "breached"}),
            ))
            .mount(&server)
            .await;
        let err = m
            .session_request(
                "POST",
                "/auth/me/password",
                Some(json!({"new_password": "x"})),
            )
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            r#"PASSWORD_REJECTED::{"reason":"breached"}"#
        );
    }

    #[tokio::test]
    async fn refresh_session_reused_reports_reason_reused() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"error": "SESSION_REUSED", "message": "x"})),
            )
            .mount(&server)
            .await;
        let mut events = m.subscribe();

        let err = m.refresh().await.unwrap_err();

        assert!(matches!(err, SessionError::Expired));
        assert!(matches!(
            events.try_recv(),
            Ok(SessionEvent::Expired(EndReason::Reused))
        ));
        assert!(store.get().is_none());
    }

    #[tokio::test]
    async fn refresh_session_expired_reports_reason_expired() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(
                ResponseTemplate::new(401).set_body_json(json!({"error": "SESSION_EXPIRED"})),
            )
            .mount(&server)
            .await;
        let mut events = m.subscribe();
        m.refresh().await.unwrap_err();
        assert!(matches!(
            events.try_recv(),
            Ok(SessionEvent::Expired(EndReason::Expired))
        ));
    }

    #[tokio::test]
    async fn signing_in_while_signed_in_ends_the_old_session() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/logout"))
            .and(header("authorization", "Bearer at-1"))
            .and(body_json(json!({"refresh_token": "rt-1"})))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        sign_in(&m, &server, tokens("at-2", "rt-2")).await;
        wait_for_logout(&server).await;

        assert_eq!(m.auth_info().unwrap().access_token, "at-2");
        assert_eq!(store.get().unwrap().refresh_token, "rt-2");
    }

    #[test]
    fn token_response_debug_redacts_tokens() {
        let t: TokenResponse = serde_json::from_value(tokens("at-secret", "rt-secret")).unwrap();
        let text = format!("{t:?}");
        assert!(!text.contains("at-secret") && !text.contains("rt-secret"));
    }

    #[tokio::test]
    async fn keyring_failure_still_logs_in_with_persisted_false() {
        let server = MockServer::start().await;
        mount_login(&server, "at-1", "rt-1").await;
        let store = Arc::new(MemoryTokenStore::new());
        store.set_fail_save(true);
        let m = manager(&store);

        let result = sign_in(&m, &server, tokens("at-1", "rt-1")).await;

        assert!(!result.persisted);
        assert_eq!(result.user["username"], json!("alice"));
        assert_eq!(m.auth_info().unwrap().access_token, "at-1");
        assert!(store.get().is_none());
    }

    #[tokio::test]
    async fn session_request_rejects_paths_outside_allowlist() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        let before = server.received_requests().await.unwrap().len();

        for (verb, p) in [
            ("GET", "/api/guilds"),
            ("DELETE", "/auth/sessions/../x"),
            ("POST", "/auth/sessions"),
            (
                "DELETE",
                "/auth/sessions/0192f0c0-0000-7000-8000-000000000001?x=1",
            ),
            (
                "DELETE",
                "/auth/sessions/0192f0c0-0000-7000-8000-000000000001/x",
            ),
            ("get", "/auth/sessions"),
        ] {
            let result = m.session_request(verb, p, None).await;
            assert!(result.is_err(), "{verb} {p} must be rejected");
        }

        assert_eq!(server.received_requests().await.unwrap().len(), before);
    }

    #[tokio::test]
    async fn session_request_sends_refresh_header() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("DELETE"))
            .and(path("/auth/sessions"))
            .and(header("x-refresh-token", "rt-1"))
            .and(header("authorization", "Bearer at-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"revoked_count": 2})))
            .expect(1)
            .mount(&server)
            .await;

        let value = m
            .session_request("DELETE", "/auth/sessions", None)
            .await
            .unwrap();

        assert_eq!(value["revoked_count"], json!(2));
    }

    #[tokio::test]
    async fn session_request_allows_revoking_one_session() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("DELETE"))
            .and(path("/auth/sessions/0192f0c0-0000-7000-8000-000000000001"))
            .and(header_exists("x-refresh-token"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let value = m
            .session_request(
                "DELETE",
                "/auth/sessions/0192f0c0-0000-7000-8000-000000000001",
                None,
            )
            .await
            .unwrap();

        assert_eq!(value, Value::Null);
    }

    #[tokio::test]
    async fn session_request_waits_for_concurrent_rotation() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(tokens("at-2", "rt-2"))
                    .set_delay(std::time::Duration::from_millis(150)),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/auth/sessions"))
            .and(header("x-refresh-token", "rt-2"))
            .and(header("authorization", "Bearer at-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"revoked_count": 1})))
            .expect(1)
            .mount(&server)
            .await;
        // A stale token would make the server revoke the current session too.
        Mock::given(method("DELETE"))
            .and(path("/auth/sessions"))
            .and(header("x-refresh-token", "rt-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"revoked_count": 2})))
            .expect(0)
            .mount(&server)
            .await;

        let (refreshed, revoked) = tokio::join!(m.refresh(), async {
            // Start while the rotation is in flight.
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            m.session_request("DELETE", "/auth/sessions", None).await
        });

        assert_eq!(refreshed.unwrap().access_token, "at-2");
        assert_eq!(revoked.unwrap()["revoked_count"], json!(1));
    }

    #[tokio::test]
    async fn session_request_rejected_refresh_ends_session_and_publishes_expiry() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("GET"))
            .and(path("/auth/sessions"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;
        let mut events = m.subscribe();

        let err = m
            .session_request("GET", "/auth/sessions", None)
            .await
            .unwrap_err();

        assert!(matches!(err, SessionError::Expired));
        assert!(matches!(events.try_recv(), Ok(SessionEvent::Expired(_))));
        assert!(m.auth_info().is_none());
        assert!(store.get().is_none());
    }

    #[tokio::test]
    async fn session_request_401_retry_publishes_new_token() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("GET"))
            .and(path("/auth/sessions"))
            .and(header("authorization", "Bearer at-1"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/auth/sessions"))
            .and(header("authorization", "Bearer at-2"))
            .and(header("x-refresh-token", "rt-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"sessions": []})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(tokens("at-2", "rt-2")))
            .expect(1)
            .mount(&server)
            .await;
        let mut events = m.subscribe();

        let value = m
            .session_request("GET", "/auth/sessions", None)
            .await
            .unwrap();

        assert_eq!(value["sessions"], json!([]));
        match events.try_recv() {
            Ok(SessionEvent::TokenRefreshed(info)) => assert_eq!(info.access_token, "at-2"),
            other => panic!("expected TokenRefreshed, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn passkey_redeem_refreshes_once_after_401() {
        // Earlier review m5: the access token may expire while the browser
        // waits; a 401 leaves the flow unspent, so refresh and retry once.
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/passkeys/desktop/redeem"))
            .and(header("authorization", "Bearer at-1"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/passkeys/desktop/redeem"))
            .and(header("authorization", "Bearer at-2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"purpose": "step_up"})))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(tokens("at-2", "rt-2")))
            .expect(1)
            .mount(&server)
            .await;

        let value = m
            .redeem_passkey_flow(&server.uri(), "f", "c", "v", true)
            .await
            .unwrap();
        assert_eq!(value["purpose"], "step_up");
    }

    #[tokio::test]
    async fn passkey_redeem_without_bearer_is_not_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/auth/passkeys/desktop/redeem"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;
        let m = manager(&Arc::new(MemoryTokenStore::new()));
        assert!(m
            .redeem_passkey_flow(&server.uri(), "f", "c", "v", false)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn logout_during_delayed_restore_keeps_state_empty() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::with_session(&server.uri(), "rt-old"));
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(tokens("at-2", "rt-2")))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/auth/me"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(me())
                    .set_delay(std::time::Duration::from_millis(200)),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/logout"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let m = manager(&store);

        let (restored, logged_out) = tokio::join!(m.restore(), async {
            // Sign out while the profile request is still pending.
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            m.logout().await
        });

        logged_out.unwrap();
        assert!(restored.user.is_none());
        assert!(m.auth_info().is_none());
        assert!(store.get().is_none());
        let auth = m.legacy_auth().read().await;
        assert!(auth.user.is_none());
        assert!(auth.access_token.is_none());
    }

    #[tokio::test]
    async fn logout_revokes_on_server_and_clears_store() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = logged_in(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/logout"))
            .and(body_json(json!({"refresh_token": "rt-1"})))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        m.logout().await.unwrap();

        assert!(store.get().is_none());
        assert!(m.auth_info().is_none());
        assert!(m.legacy_auth().read().await.user.is_none());
    }

    #[test]
    fn next_wake_is_lead_before_expiry_and_bounded() {
        let timing = SchedulerTiming::default();
        let now = 1_000_000;
        // 15 min token: due 60 s before expiry, but re-check at least every max_sleep.
        assert_eq!(
            next_wake(now + 900_000, None, now, &timing),
            Some(timing.max_sleep)
        );
        assert_eq!(
            next_wake(now + 100_000, None, now, &timing),
            Some(std::time::Duration::from_secs(40))
        );
        // Within the lead: refresh now.
        assert_eq!(next_wake(now + 10_000, None, now, &timing), None);
        // After a transient failure: wait for the retry hold.
        assert_eq!(
            next_wake(now + 10_000, Some(now + 30_000), now, &timing),
            Some(std::time::Duration::from_secs(30))
        );
        // Never wake more often than the minimum delay.
        assert_eq!(
            next_wake(now + 10_000, Some(now + 1_000), now, &timing),
            Some(timing.min_delay)
        );
        assert!(timing.min_delay >= std::time::Duration::from_secs(5));
    }

    fn fast_timing() -> SchedulerTiming {
        SchedulerTiming {
            lead: std::time::Duration::from_mins(1),
            min_delay: std::time::Duration::from_millis(10),
            retry_delay: std::time::Duration::from_millis(50),
            quick_retries: 20,
            slow_retry_delay: std::time::Duration::from_millis(50),
            max_sleep: std::time::Duration::from_millis(50),
        }
    }

    async fn expiring_session(
        server: &MockServer,
        store: &Arc<MemoryTokenStore>,
    ) -> Arc<SessionManager> {
        // expires_in 30 s < 60 s lead: the scheduler refreshes immediately.
        let mut body = tokens("at-1", "rt-1");
        body["expires_in"] = json!(30);
        Mock::given(method("POST"))
            .and(path("/auth/login"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/auth/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(me()))
            .mount(server)
            .await;
        let m = Arc::new(manager(store));
        let mut tokens_body = tokens("at-1", "rt-1");
        tokens_body["expires_in"] = json!(30);
        sign_in(&m, server, tokens_body).await;
        m
    }

    #[tokio::test]
    async fn scheduler_retries_transient_failure_and_keeps_token() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = expiring_session(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(tokens("at-2", "rt-2")))
            .mount(&server)
            .await;
        let mut rx = m.subscribe();
        let task = tokio::spawn(run_refresh_loop(m.clone(), fast_timing()));

        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        task.abort();

        match event {
            SessionEvent::TokenRefreshed(info) => assert_eq!(info.access_token, "at-2"),
            SessionEvent::Expired(_) => panic!("a 503 must not end the session"),
            SessionEvent::NotRemembered => panic!("the store works"),
        }
        assert_eq!(store.get().unwrap().refresh_token, "rt-2");
    }

    /// The token still has 15 minutes: without the owed refresh nobody would
    /// ask again before the server stops repeating the lost answer.
    #[tokio::test]
    async fn scheduler_repeats_a_refresh_that_failed_elsewhere() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = Arc::new(logged_in(&server, &store).await);
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(502))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(tokens("at-2", "rt-2")))
            .expect(1)
            .mount(&server)
            .await;
        let task = tokio::spawn(run_refresh_loop(m.clone(), fast_timing()));
        let mut rx = m.subscribe();

        assert!(m.refresh().await.is_err());
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        // Settled: no further refresh until the new token is due.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        task.abort();

        assert!(matches!(event, SessionEvent::TokenRefreshed(info) if info.access_token == "at-2"));
        assert_eq!(store.get().unwrap().refresh_token, "rt-2");
    }

    #[tokio::test]
    async fn scheduler_emits_expired_on_rejected_refresh() {
        let server = MockServer::start().await;
        let store = Arc::new(MemoryTokenStore::new());
        let m = expiring_session(&server, &store).await;
        Mock::given(method("POST"))
            .and(path("/auth/refresh"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let mut rx = m.subscribe();
        let task = tokio::spawn(run_refresh_loop(m.clone(), fast_timing()));

        let event = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        task.abort();

        assert!(matches!(event, SessionEvent::Expired(EndReason::Expired)));
        assert!(store.get().is_none());
    }
}
