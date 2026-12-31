//! OIDC/OAuth2 Provider Management
//!
//! Supports both OIDC discovery (Google) and manual `OAuth2` endpoints (GitHub).
//! Client secrets are encrypted at rest using AES-256-GCM.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use base64::Engine as _;
use openidconnect::core::{CoreClient, CoreProviderMetadata, CoreResponseType};
use openidconnect::{
    AsyncHttpClient, AuthenticationFlow, AuthorizationCode, ClientId, ClientSecret, CsrfToken,
    EndpointMaybeSet, EndpointNotSet, EndpointSet, HttpClientError, HttpRequest, HttpResponse,
    IssuerUrl, Nonce, OAuth2TokenResponse, PkceCodeChallenge, PkceCodeVerifier, RedirectUrl, Scope,
};
use rand::RngExt;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use sqlx::PgPool;
use tokio::sync::RwLock;
use tracing::{info, warn};
use uuid::Uuid;

use super::mfa_crypto::{decrypt_mfa_secret, encrypt_mfa_secret};
use crate::db::{self, OidcProviderRow, PublicOidcProvider};

/// Type alias for the OIDC client returned by `from_provider_metadata`.
///
/// Discovery sets `AuthUrl`, but `TokenUrl` and `UserInfoUrl` are `EndpointMaybeSet`
/// (they might not be in the provider metadata).
type DiscoveredClient = CoreClient<
    EndpointSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointNotSet,
    EndpointMaybeSet,
    EndpointMaybeSet,
>;

/// The identity a provider proved for one finished flow.
#[derive(Debug, Clone)]
pub struct OidcUserInfo {
    /// The provider's issuer ([`OidcProviderRow::identity_issuer`]) as
    /// configured for this exchange.
    pub issuer: String,
    /// Provider-specific subject identifier: the `sub` of the verified ID
    /// token, or the user-info subject of a manual `OAuth2` provider, which
    /// has no ID token.
    pub subject: String,
    /// User's email address.
    pub email: Option<String>,
}

/// OIDC state stored in Redis during the auth flow.
///
/// Deserialized through [`OidcFlowStateWire`] so states written before the
/// `purpose` field existed (a bare `link_user_id`, or neither) still finish
/// as the flow they were started as.
#[derive(Debug, Serialize, Deserialize)]
#[serde(from = "OidcFlowStateWire")]
pub struct OidcFlowState {
    /// Provider slug.
    pub slug: String,
    /// PKCE code verifier (base64).
    pub pkce_verifier: String,
    /// Nonce for ID token verification.
    pub nonce: String,
    /// Redirect URI for callback.
    pub redirect_uri: String,
    /// When the state was created (for debugging).
    pub created_at: i64,
    /// What the flow is for: login, link or re-authentication. Exactly one;
    /// the callback finishes the flow according to it.
    pub purpose: OidcFlowPurpose,
    /// Desktop (Tauri) loopback address the server hands the flow result to
    /// after it has exchanged the code at its own callback. `None` is the
    /// browser popup flow (result via `postMessage`). Never sent to the provider.
    ///
    /// Flow states stored before this field existed deserialize as `None`
    /// (browser). Such in-flight *desktop* flows cannot complete and must be
    /// restarted; the states expire after 10 minutes, so no migration is needed.
    #[serde(default)]
    pub client_redirect_uri: Option<String>,
    /// Desktop login only: S256 challenge (unpadded base64url SHA-256 of the
    /// desktop's verifier) the hand-off code is bound to. `None` for every
    /// other flow; a desktop login state without one cannot complete.
    #[serde(default)]
    pub client_challenge: Option<String>,
    /// v1.0 login (C27, C29 step 8): how the result reaches a native app.
    /// `None` is the browser popup (or the identity-link flow).
    #[serde(default)]
    pub native: Option<NativeLogin>,
}

/// A native app's OIDC sign-in start (C27 OIDC variant, C29 step 8).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "app", rename_all = "snake_case")]
pub enum NativeLogin {
    /// The desktop app: the hand-off page posts `flow_id` + `code` to its
    /// loopback listener.
    Desktop {
        flow_id: Uuid,
        loopback: crate::auth::passkeys::desktop_page::LoopbackTarget,
    },
    /// The Android app: its Custom Tab gets only `kaiku://auth/callback?code=…`.
    Android,
}

/// What an OIDC flow is for; persisted in the encrypted flow state so the
/// shared callback knows how to finish it. The variants exclude each other.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OidcFlowPurpose {
    /// Log in with the provider (an account must be linked already).
    #[default]
    Login,
    /// Link the provider identity to this signed-in user; the session that
    /// started the flow, if known (an identity linked from an elevated session
    /// may confirm re-authentication right away, C24).
    Link {
        user_id: Uuid,
        #[serde(default)]
        session_id: Option<Uuid>,
    },
    /// A fresh sign-in (`prompt=login`, `max_age=0`) as the factor of an
    /// account request (C27); the callback hands back a one-time `oidc_code`.
    RequestFactor,
}

impl OidcFlowPurpose {
    /// Short name for logs.
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Login => "login",
            Self::Link { .. } => "link",
            Self::RequestFactor => "request_factor",
        }
    }
}

/// Serialized form of [`OidcFlowState`], also accepting the legacy
/// `link_user_id` field of states written before `purpose` existed.
#[derive(Deserialize)]
struct OidcFlowStateWire {
    slug: String,
    pkce_verifier: String,
    nonce: String,
    redirect_uri: String,
    created_at: i64,
    #[serde(default)]
    purpose: Option<OidcFlowPurpose>,
    #[serde(default)]
    link_user_id: Option<Uuid>,
    #[serde(default)]
    client_redirect_uri: Option<String>,
    #[serde(default)]
    client_challenge: Option<String>,
    #[serde(default)]
    native: Option<NativeLogin>,
}

impl From<OidcFlowStateWire> for OidcFlowState {
    fn from(wire: OidcFlowStateWire) -> Self {
        let purpose = match (wire.purpose, wire.link_user_id) {
            (Some(purpose), _) => purpose,
            (None, Some(user_id)) => OidcFlowPurpose::Link {
                user_id,
                session_id: None,
            },
            (None, None) => OidcFlowPurpose::Login,
        };
        Self {
            slug: wire.slug,
            pkce_verifier: wire.pkce_verifier,
            nonce: wire.nonce,
            redirect_uri: wire.redirect_uri,
            created_at: wire.created_at,
            purpose,
            client_redirect_uri: wire.client_redirect_uri,
            client_challenge: wire.client_challenge,
            native: wire.native,
        }
    }
}

/// Verified ID token claims needed for re-authentication.
#[derive(Debug, Clone)]
pub struct VerifiedIdClaims {
    /// The provider's issuer, as in [`OidcUserInfo::issuer`].
    pub issuer: String,
    /// `sub` of the verified ID token.
    pub subject: String,
    /// `auth_time`, when the provider sent it.
    pub auth_time: Option<chrono::DateTime<chrono::Utc>>,
}

/// Where an OIDC flow sends the provider and, afterwards, the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlowRedirects {
    /// `redirect_uri` sent to the provider (and repeated in the code exchange).
    pub provider_redirect_uri: String,
    /// Desktop loopback return address; `None` for the browser flow.
    pub client_redirect_uri: Option<String>,
}

/// Why [`resolve_flow_redirects`] refused a flow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowRedirectError {
    /// The client-supplied return address is not an `http` loopback URL.
    InvalidClientRedirect,
    /// `PUBLIC_URL` is not configured, so the server callback is unknown.
    MissingPublicUrl,
}

/// Whether `url` matches the desktop return-address contract.
///
/// `http://{localhost|127.0.0.1}[:port]/callback[?flow=<per-flow value>]`:
/// no userinfo, no fragment, no other query, path exactly `/callback`, any port.
pub fn is_loopback_client_redirect(url: &openidconnect::url::Url) -> bool {
    matches!(
        (url.scheme(), url.host_str()),
        ("http", Some("localhost" | "127.0.0.1"))
    ) && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/callback"
        && url.query().is_none_or(is_client_flow_query)
        && url.fragment().is_none()
}

/// Resolve the provider and client redirect targets for a new flow.
///
/// `client_redirect_uri` is the optional desktop loopback address from the
/// authorize request; `public_url` is the server's `PUBLIC_URL`.
///
/// The provider always redirects to the server's own `/auth/oidc/callback`:
/// only the server holds the PKCE verifier and client secret, so only it can
/// exchange the code. A desktop loopback address is kept separately and used
/// solely to hand the result back once the server has finished the flow.
pub fn resolve_flow_redirects(
    client_redirect_uri: Option<&str>,
    public_url: Option<&str>,
) -> Result<FlowRedirects, FlowRedirectError> {
    let client_redirect_uri = client_redirect_uri
        .map(|uri| {
            openidconnect::url::Url::parse(uri)
                .ok()
                .filter(is_loopback_client_redirect)
                .map(|_| uri.to_string())
                .ok_or(FlowRedirectError::InvalidClientRedirect)
        })
        .transpose()?;
    let public_url = public_url.ok_or(FlowRedirectError::MissingPublicUrl)?;
    Ok(FlowRedirects {
        provider_redirect_uri: format!("{}/auth/oidc/callback", public_url.trim_end_matches('/')),
        client_redirect_uri,
    })
}

/// The desktop loopback URL to hand a finished flow's result to, or `None` for
/// the browser popup flow. Re-validates the stored address (defence in depth).
pub fn client_return_url(flow_state: &OidcFlowState) -> Option<openidconnect::url::Url> {
    flow_state
        .client_redirect_uri
        .as_deref()
        .and_then(|uri| openidconnect::url::Url::parse(uri).ok())
        .filter(is_loopback_client_redirect)
}

/// Whether every byte of `s` is base64url (`A-Z a-z 0-9 - _`) and its length
/// is within `min..=max`.
fn is_base64url(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Query the desktop may carry in its return address: exactly one per-flow
/// value `flow=<base64url, 22–128 chars>`, handed back unchanged so the
/// desktop listener can tell its own flow from stray requests.
fn is_client_flow_query(query: &str) -> bool {
    query
        .strip_prefix("flow=")
        .is_some_and(|v| is_base64url(v, 22, 128))
}

/// Whether `challenge` has the form of an S256 client challenge: an unpadded
/// base64url SHA-256 digest (43 characters).
pub fn is_valid_client_challenge(challenge: &str) -> bool {
    is_base64url(challenge, 43, 43)
}

/// Whether `verifier` (RFC 7636 charset and length, 43–128) hashes to
/// `challenge` with S256. Compared in constant time.
pub fn client_challenge_matches(verifier: &str, challenge: &str) -> bool {
    let verifier_ok = (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
    if !verifier_ok || !is_valid_client_challenge(challenge) {
        return false;
    }
    let computed = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(sha2::Sha256::digest(verifier.as_bytes()));
    // Length-fixed XOR fold (both sides are 43 bytes), no early exit. Not a
    // vetted primitive, but the code is consumed before this check, so a
    // timing difference could not be retried against the same grant.
    computed
        .bytes()
        .zip(challenge.bytes())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

/// Lifetime of a desktop hand-off code.
pub const OIDC_HANDOFF_TTL_SECS: i64 = 60;

/// What a desktop hand-off code grants once redeemed with the verifier
/// (`POST /auth/oidc/desktop/exchange`). Stored in Valkey under
/// [`handoff_key`] for at most [`OIDC_HANDOFF_TTL_SECS`]; holds no token.
#[derive(Debug, Serialize, Deserialize)]
pub struct OidcHandoffGrant {
    /// The account the provider login resolved to.
    pub user_id: Uuid,
    /// The linked identity it resolved through; it must still be linked when
    /// the code is redeemed. A record without it is no grant.
    pub identity_id: Uuid,
    /// Provider slug (logs).
    pub slug: String,
    /// S256 challenge from the authorize request.
    pub client_challenge: String,
    /// Unix seconds when the code was issued.
    pub created_at: i64,
}

/// Valkey key of a hand-off code (only its SHA-256 is stored).
pub fn handoff_key(code: &str) -> String {
    format!(
        "oidc:handoff:{}",
        hex::encode(sha2::Sha256::digest(code.as_bytes()))
    )
}

/// Lifetime of a link code.
pub const OIDC_LINK_TTL_SECS: i64 = 60;

/// What a link code stands for: the provider identity that was proven at the
/// callback and the session that started the link.
///
/// Only that session can redeem it (`POST /auth/me/identities/link`). Stored
/// in Valkey under [`link_key`] for at most [`OIDC_LINK_TTL_SECS`].
#[derive(Debug, Serialize, Deserialize)]
pub struct OidcLinkGrant {
    /// The account the identity is to be linked to.
    pub user_id: Uuid,
    /// The session that started the link.
    pub session_id: Uuid,
    /// Provider slug.
    pub slug: String,
    /// The issuer that proved the identity; it must still be the provider's.
    pub issuer: String,
    /// The provider's subject.
    pub subject: String,
    /// The provider's e-mail address (shown in Settings).
    pub email: Option<String>,
    /// Unix seconds when the code was issued.
    pub created_at: i64,
}

/// Valkey key of a link code (only its SHA-256 is stored).
pub fn link_key(code: &str) -> String {
    format!(
        "oidc:link:{}",
        hex::encode(sha2::Sha256::digest(code.as_bytes()))
    )
}

/// A fresh one-time code (sign-in hand-off, request factor, link): 32 random bytes, unpadded
/// base64url.
pub fn new_handoff_code() -> String {
    let bytes: [u8; 32] = rand::rng().random();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Cached provider configuration with pre-built client.
struct CachedProvider {
    row: OidcProviderRow,
    /// Pre-built openidconnect client: always there for a provider with an
    /// issuer address, never for a manual one ([`Self::discovered`]).
    oidc_client: Option<DiscoveredClient>,
}

impl CachedProvider {
    /// The discovered client, `None` for a manual provider. A provider with
    /// an issuer address is never used by its manual addresses.
    fn discovered(&self) -> anyhow::Result<Option<&DiscoveredClient>> {
        if self.oidc_client.is_none() && self.row.discovery_issuer().is_some() {
            anyhow::bail!(
                "Provider {} has an issuer but was not discovered",
                self.row.slug
            );
        }
        Ok(self.oidc_client.as_ref())
    }
}

/// A provider that is enabled but not loaded is tried again at most once in
/// this time.
const PROVIDER_RETRY_PAUSE: Duration = Duration::from_secs(30);

/// How long a provider may take to answer one request.
const PROVIDER_TIMEOUT: Duration = Duration::from_secs(10);

/// Manages OIDC/OAuth2 providers loaded from the database.
pub struct OidcProviderManager {
    providers: RwLock<HashMap<String, Arc<CachedProvider>>>,
    /// Enabled providers that could not be loaded, with the last try (`None`:
    /// not tried yet).
    missing: Mutex<HashMap<String, Option<Instant>>>,
    /// Held while providers are read from the database and put into
    /// `providers`, so that an older reading never replaces a newer one.
    loading: tokio::sync::Mutex<()>,
    retry_pause: Duration,
    encryption_key: Vec<u8>,
    http_client: OidcHttpClient,
}

/// Sends the `openidconnect` crate's requests with the server's `reqwest`
/// version (the crate itself only supports an older one).
struct OidcHttpClient(reqwest::Client);

impl<'c> AsyncHttpClient<'c> for OidcHttpClient {
    type Error = HttpClientError<reqwest::Error>;
    type Future = Pin<Box<dyn Future<Output = Result<HttpResponse, Self::Error>> + Send + 'c>>;

    fn call(&'c self, request: HttpRequest) -> Self::Future {
        Box::pin(async move {
            let request = request.try_into().map_err(Box::new)?;
            let response = self.0.execute(request).await.map_err(Box::new)?;
            let mut builder = openidconnect::http::Response::builder()
                .status(response.status())
                .version(response.version());
            for (name, value) in response.headers() {
                builder = builder.header(name, value);
            }
            let body = response.bytes().await.map_err(Box::new)?.to_vec();
            builder.body(body).map_err(HttpClientError::Http)
        })
    }
}

/// Build a shared reqwest client for OIDC operations.
///
/// Disables redirects to prevent SSRF via authorization server responses.
fn build_oidc_http_client() -> OidcHttpClient {
    let client = reqwest::ClientBuilder::new()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(PROVIDER_TIMEOUT)
        // Some providers (GitHub's API) refuse a request without one.
        .user_agent(concat!("kaiku-server/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("Failed to build OIDC HTTP client");
    OidcHttpClient(client)
}

impl OidcProviderManager {
    /// Create a new manager with the given encryption key.
    pub fn new(encryption_key: Vec<u8>) -> Self {
        Self {
            providers: RwLock::new(HashMap::new()),
            missing: Mutex::new(HashMap::new()),
            loading: tokio::sync::Mutex::new(()),
            retry_pause: PROVIDER_RETRY_PAUSE,
            encryption_key,
            http_client: build_oidc_http_client(),
        }
    }

    /// Another pause between two tries to load a missing provider (tests).
    #[must_use]
    pub const fn with_retry_pause(mut self, pause: Duration) -> Self {
        self.retry_pause = pause;
        self
    }

    /// Load (or reload) all enabled providers from the database.
    ///
    /// A provider with an issuer address whose discovery fails is not
    /// available until a later try discovers it ([`Self::ensure_loaded`]).
    pub async fn load_providers(&self, pool: &PgPool) -> anyhow::Result<()> {
        let _loading = self.loading.lock().await;
        self.load_all(pool).await
    }

    /// [`Self::load_providers`] after the provider `slug` was changed. When
    /// that fails, `slug` is not available any more instead of being used as
    /// it was; the next flow that asks for it loads it.
    pub async fn reload_changed(&self, pool: &PgPool, slug: &str) -> anyhow::Result<()> {
        let _loading = self.loading.lock().await;
        let loaded = self.load_all(pool).await;
        if loaded.is_err() {
            self.providers.write().await.remove(slug);
            self.missing().insert(slug.to_string(), None);
        }
        loaded
    }

    /// Load the provider `slug` if it is enabled in the database but not
    /// loaded, for example because its discovery failed at the start. Tried
    /// at most once per pause (30 s); between two tries the provider stays
    /// missing.
    pub async fn ensure_loaded(&self, pool: &PgPool, slug: &str) {
        if self.is_loaded(slug).await {
            return;
        }
        // Only names of configured providers are remembered.
        if self.enabled_row(pool, slug).await.is_none() || !self.claim_try(slug) {
            return;
        }
        let _loading = self.loading.lock().await;
        if self.is_loaded(slug).await {
            return;
        }
        // Read again: the provider may have changed during the wait.
        let Some(row) = self.enabled_row(pool, slug).await else {
            return;
        };
        match self.build_cached_provider(row).await {
            Ok(cached) => {
                info!(slug = %slug, "Loaded OIDC provider");
                self.providers
                    .write()
                    .await
                    .insert(slug.to_string(), Arc::new(cached));
                self.missing().remove(slug);
            }
            Err(e) => {
                warn!(slug = %slug, error = %e, "Failed to load OIDC provider; it is tried again when someone asks for it");
            }
        }
    }

    /// Try the providers that could not be loaded again, in the background.
    ///
    /// Called when the providers are listed: a missing one is not offered on
    /// the sign-in page, so no flow would ask for it.
    pub fn retry_missing(self: &Arc<Self>, pool: &PgPool) {
        let due: Vec<String> = self
            .missing()
            .iter()
            .filter(|(_, last)| self.is_due(**last))
            .map(|(slug, _)| slug.clone())
            .collect();
        if due.is_empty() {
            return;
        }
        let (manager, pool) = (Arc::clone(self), pool.clone());
        tokio::spawn(async move {
            for slug in due {
                manager.ensure_loaded(&pool, &slug).await;
            }
        });
    }

    fn missing(&self) -> std::sync::MutexGuard<'_, HashMap<String, Option<Instant>>> {
        self.missing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_due(&self, last: Option<Instant>) -> bool {
        last.is_none_or(|last| last.elapsed() >= self.retry_pause)
    }

    /// Whether `slug` may be tried now; if so, this is its latest try.
    fn claim_try(&self, slug: &str) -> bool {
        let mut missing = self.missing();
        let due = self.is_due(missing.get(slug).copied().flatten());
        if due {
            missing.insert(slug.to_string(), Some(Instant::now()));
        }
        due
    }

    async fn is_loaded(&self, slug: &str) -> bool {
        self.providers.read().await.contains_key(slug)
    }

    /// The enabled provider `slug` from the database. One that is gone or
    /// switched off is not missing any more.
    async fn enabled_row(&self, pool: &PgPool, slug: &str) -> Option<OidcProviderRow> {
        match db::get_oidc_provider_by_slug(pool, slug).await {
            Ok(row) if row.enabled => Some(row),
            Ok(_) | Err(sqlx::Error::RowNotFound) => {
                self.missing().remove(slug);
                None
            }
            // Logged by the query.
            Err(_) => None,
        }
    }

    /// Read and build all enabled providers; the caller holds `loading`.
    async fn load_all(&self, pool: &PgPool) -> anyhow::Result<()> {
        let rows = db::list_oidc_providers(pool).await?;
        let mut map = HashMap::new();
        let mut missing = HashMap::new();

        for row in rows {
            let slug = row.slug.clone();
            match self.build_cached_provider(row).await {
                Ok(cached) => {
                    info!(slug = %cached.row.slug, "Loaded OIDC provider");
                    map.insert(cached.row.slug.clone(), Arc::new(cached));
                }
                Err(e) => {
                    warn!(slug = %slug, error = %e, "Failed to load OIDC provider; it is tried again when someone asks for it");
                    missing.insert(slug, Some(Instant::now()));
                }
            }
        }

        *self.providers.write().await = map;
        *self.missing() = missing;
        Ok(())
    }

    /// Build a cached provider from a database row.
    async fn build_cached_provider(&self, row: OidcProviderRow) -> anyhow::Result<CachedProvider> {
        let oidc_client = match row.discovery_issuer() {
            Some(issuer_url) => Some(self.build_oidc_client(&row, issuer_url).await?),
            None => None,
        };

        Ok(CachedProvider { row, oidc_client })
    }

    /// Build an openidconnect `CoreClient` via OIDC discovery.
    async fn build_oidc_client(
        &self,
        row: &OidcProviderRow,
        issuer_url: &str,
    ) -> anyhow::Result<DiscoveredClient> {
        let issuer = IssuerUrl::new(issuer_url.to_string())?;
        let metadata = CoreProviderMetadata::discover_async(issuer, &self.http_client).await?;

        let client_secret = self.decrypt_secret(&row.client_secret_encrypted)?;

        let client = CoreClient::from_provider_metadata(
            metadata,
            ClientId::new(row.client_id.clone()),
            Some(ClientSecret::new(client_secret)),
        );

        Ok(client)
    }

    /// The loaded provider `slug`. One flow step works on one snapshot, also
    /// when an admin changes the provider meanwhile.
    async fn provider(&self, slug: &str) -> anyhow::Result<Arc<CachedProvider>> {
        self.providers
            .read()
            .await
            .get(slug)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Provider not found: {slug}"))
    }

    /// Get a provider's row by slug.
    pub async fn get_provider_row(&self, slug: &str) -> Option<OidcProviderRow> {
        self.providers.read().await.get(slug).map(|p| p.row.clone())
    }

    /// List public info for all enabled providers.
    pub async fn list_public(&self) -> Vec<PublicOidcProvider> {
        let providers = self.providers.read().await;
        let mut list: Vec<_> = providers
            .values()
            .filter(|p| p.row.enabled)
            .map(|p| PublicOidcProvider {
                slug: p.row.slug.clone(),
                display_name: p.row.display_name.clone(),
                icon_hint: p.row.icon_hint.clone(),
            })
            .collect();
        list.sort_by_key(|p| p.slug.clone());
        list
    }

    /// Generate authorization URL for a provider.
    ///
    /// Returns (`auth_url`, state, nonce, `pkce_verifier`).
    pub async fn generate_auth_url(
        &self,
        slug: &str,
        redirect_uri: &str,
    ) -> anyhow::Result<(String, String, String, String)> {
        self.generate_auth_url_with(slug, redirect_uri, false).await
    }

    /// Whether the provider uses OIDC discovery, so its code exchange returns
    /// a verified ID token (needed for re-authentication).
    pub async fn issues_id_tokens(&self, slug: &str) -> bool {
        self.providers
            .read()
            .await
            .get(slug)
            .is_some_and(|p| p.oidc_client.is_some())
    }

    /// Like [`Self::generate_auth_url`]; `force_login` asks the provider for
    /// a fresh login (`prompt=login`, `max_age=0`), as re-authentication
    /// needs. It is only honoured by OIDC discovery providers.
    pub async fn generate_auth_url_with(
        &self,
        slug: &str,
        redirect_uri: &str,
        force_login: bool,
    ) -> anyhow::Result<(String, String, String, String)> {
        let cached = self.provider(slug).await?;

        let (pkce_challenge, pkce_verifier) = PkceCodeChallenge::new_random_sha256();
        let state = CsrfToken::new_random();
        let nonce = Nonce::new_random();

        let auth_url = if let Some(client) = cached.discovered()? {
            // OIDC discovery flow
            let state_clone = state.clone();
            let nonce_clone = nonce.clone();
            let mut request = client
                .authorize_url(
                    AuthenticationFlow::<CoreResponseType>::AuthorizationCode,
                    move || state_clone,
                    move || nonce_clone,
                )
                .set_redirect_uri(std::borrow::Cow::Owned(RedirectUrl::new(
                    redirect_uri.to_string(),
                )?))
                .set_pkce_challenge(pkce_challenge)
                .add_scopes(
                    cached
                        .row
                        .scopes
                        .split_whitespace()
                        .map(|s| Scope::new(s.to_string())),
                );
            if force_login {
                request = request
                    .add_prompt(openidconnect::core::CoreAuthPrompt::Login)
                    .set_max_age(std::time::Duration::ZERO);
            }
            let (url, _, _) = request.url();
            url.to_string()
        } else {
            // Manual OAuth2 endpoints (GitHub etc.)
            let auth_endpoint = cached
                .row
                .authorization_url
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("No authorization URL for provider {slug}"))?;

            let mut url = openidconnect::url::Url::parse(auth_endpoint)?;
            url.query_pairs_mut()
                .append_pair("client_id", &cached.row.client_id)
                .append_pair("redirect_uri", redirect_uri)
                .append_pair("state", state.secret())
                .append_pair("scope", &cached.row.scopes)
                .append_pair("response_type", "code")
                .append_pair("code_challenge", pkce_challenge.as_str())
                .append_pair("code_challenge_method", "S256");
            url.to_string()
        };

        Ok((
            auth_url,
            state.secret().clone(),
            nonce.secret().clone(),
            pkce_verifier.secret().clone(),
        ))
    }

    /// Finish a flow: exchange the authorization code and establish who
    /// signed in.
    ///
    /// For a provider found by discovery the identity is the `sub` of the
    /// verified ID token, and the user info must name the same one. A manual
    /// `OAuth2` provider (GitHub) has no ID token; its user info names the
    /// identity.
    pub async fn identify(
        &self,
        slug: &str,
        code: &str,
        pkce_verifier: &str,
        redirect_uri: &str,
        nonce: &str,
    ) -> anyhow::Result<OidcUserInfo> {
        let cached = self.provider(slug).await?;
        let (access_token, claims) = self
            .exchange(&cached, code, pkce_verifier, redirect_uri, nonce)
            .await?;
        let user_info = self.user_info(&cached, &access_token).await?;
        if claims.is_some_and(|c| c.subject != user_info.subject) {
            anyhow::bail!("The user info names another subject than the ID token");
        }
        Ok(user_info)
    }

    /// Exchange an authorization code and return the verified ID token
    /// claims (signature, issuer, audience, expiry and nonce checked);
    /// `None` only for a manual `OAuth2` provider.
    pub async fn exchange_code_verified(
        &self,
        slug: &str,
        code: &str,
        pkce_verifier: &str,
        redirect_uri: &str,
        nonce: &str,
    ) -> anyhow::Result<Option<VerifiedIdClaims>> {
        let cached = self.provider(slug).await?;
        let (_, claims) = self
            .exchange(&cached, code, pkce_verifier, redirect_uri, nonce)
            .await?;
        Ok(claims)
    }

    /// The code exchange: the access token and the verified ID token claims.
    /// A provider found by discovery must send an ID token.
    async fn exchange(
        &self,
        cached: &CachedProvider,
        code: &str,
        pkce_verifier: &str,
        redirect_uri: &str,
        nonce: &str,
    ) -> anyhow::Result<(String, Option<VerifiedIdClaims>)> {
        let slug = &cached.row.slug;
        let verifier = PkceCodeVerifier::new(pkce_verifier.to_string());

        if let Some(client) = cached.discovered()? {
            // OIDC flow — exchange_code returns Result because TokenUrl is MaybeSet
            let token_response = client
                .exchange_code(AuthorizationCode::new(code.to_string()))
                .map_err(|e| anyhow::anyhow!("Token endpoint not configured: {e}"))?
                .set_redirect_uri(std::borrow::Cow::Owned(RedirectUrl::new(
                    redirect_uri.to_string(),
                )?))
                .set_pkce_verifier(verifier)
                .request_async(&self.http_client)
                .await
                .map_err(|e| anyhow::anyhow!("Token exchange failed: {e}"))?;

            // Verify the ID token (incl. nonce)
            let id_token = token_response
                .extra_fields()
                .id_token()
                .ok_or_else(|| anyhow::anyhow!("The provider sent no ID token"))?;
            let claims = id_token
                .claims(&client.id_token_verifier(), &Nonce::new(nonce.to_string()))
                .map_err(|e| anyhow::anyhow!("ID token verification failed: {e}"))?;
            let verified = VerifiedIdClaims {
                issuer: cached.row.identity_issuer(),
                subject: claims.subject().to_string(),
                auth_time: claims.auth_time(),
            };

            let access_token = token_response.access_token().secret().clone();

            Ok((access_token, Some(verified)))
        } else {
            // Manual OAuth2 (GitHub etc.)
            let token_url = cached
                .row
                .token_url
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("No token URL for provider {slug}"))?;

            let client_secret = self.decrypt_secret(&cached.row.client_secret_encrypted)?;

            // This client follows no redirect: the secret, the code and the
            // verifier go only to the configured address.
            let resp = self
                .http_client
                .0
                .post(token_url)
                .header("Accept", "application/json")
                .form(&[
                    ("client_id", cached.row.client_id.as_str()),
                    ("client_secret", &client_secret),
                    ("code", code),
                    ("redirect_uri", redirect_uri),
                    ("code_verifier", pkce_verifier),
                    ("grant_type", "authorization_code"),
                ])
                .send()
                .await?;
            if !resp.status().is_success() {
                anyhow::bail!("Token endpoint answered {}", resp.status());
            }

            let body: serde_json::Value = resp.json().await?;

            let access_token = body["access_token"]
                .as_str()
                .ok_or_else(|| {
                    let err = body["error"].as_str().unwrap_or("unknown");
                    let desc = body["error_description"].as_str().unwrap_or("");
                    anyhow::anyhow!("Token exchange failed: {err} {desc}")
                })?
                .to_string();

            Ok((access_token, None))
        }
    }

    /// The provider's user info for `access_token`.
    async fn user_info(
        &self,
        cached: &CachedProvider,
        access_token: &str,
    ) -> anyhow::Result<OidcUserInfo> {
        // A provider with an issuer uses only what its discovery named,
        // whatever addresses are entered next to it.
        if let Some(client) = cached.discovered()? {
            return self
                .discovered_user_info(cached, client, access_token)
                .await;
        }
        let userinfo_url = cached
            .row
            .userinfo_url
            .as_deref()
            .filter(|url| !url.is_empty())
            .ok_or_else(|| anyhow::anyhow!("No userinfo URL for provider {}", cached.row.slug))?;

        let resp = self
            .http_client
            .0
            .get(userinfo_url)
            .header("Authorization", format!("Bearer {access_token}"))
            .header("Accept", "application/json")
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("User info endpoint answered {}", resp.status());
        }

        let body: serde_json::Value = resp.json().await?;

        // GitHub uses "id" (integer), standard OIDC uses "sub"
        let subject = body["sub"]
            .as_str()
            .map(String::from)
            .or_else(|| body["id"].as_u64().map(|id| id.to_string()))
            .ok_or_else(|| anyhow::anyhow!("No subject identifier in userinfo response"))?;

        Ok(OidcUserInfo {
            issuer: cached.row.identity_issuer(),
            subject,
            email: body["email"].as_str().map(String::from),
        })
    }

    /// The user info from the endpoint the provider's discovery named.
    async fn discovered_user_info(
        &self,
        cached: &CachedProvider,
        client: &DiscoveredClient,
        access_token: &str,
    ) -> anyhow::Result<OidcUserInfo> {
        // user_info returns Result because UserInfoUrl is MaybeSet; the
        // subject is compared with the ID token's in `identify`.
        let userinfo_endpoint = client
            .user_info(
                openidconnect::AccessToken::new(access_token.to_string()),
                None,
            )
            .map_err(|e| anyhow::anyhow!("Userinfo not supported: {e}"))?;

        let claims: openidconnect::UserInfoClaims<
            openidconnect::EmptyAdditionalClaims,
            openidconnect::core::CoreGenderClaim,
        > = userinfo_endpoint
            .request_async(&self.http_client)
            .await
            .map_err(|e| anyhow::anyhow!("Userinfo request failed: {e}"))?;

        Ok(OidcUserInfo {
            issuer: cached.row.identity_issuer(),
            subject: claims.subject().to_string(),
            email: claims.email().map(|e| e.to_string()),
        })
    }

    /// Encrypt a client secret for storage.
    pub fn encrypt_secret(&self, secret: &str) -> anyhow::Result<String> {
        encrypt_mfa_secret(secret, &self.encryption_key)
            .map_err(|e| anyhow::anyhow!("Failed to encrypt secret: {e}"))
    }

    /// Decrypt a stored client secret.
    pub fn decrypt_secret(&self, encrypted: &str) -> anyhow::Result<String> {
        decrypt_mfa_secret(encrypted, &self.encryption_key)
            .map_err(|e| anyhow::anyhow!("Failed to decrypt secret: {e}"))
    }

    /// Seed a provider from legacy environment variables (backward compatibility).
    pub async fn seed_from_env(
        &self,
        config: &crate::config::Config,
        pool: &PgPool,
    ) -> anyhow::Result<()> {
        let (Some(issuer_url), Some(client_id), Some(client_secret)) = (
            config.oidc_issuer_url.as_ref(),
            config.oidc_client_id.as_ref(),
            config.oidc_client_secret.as_ref(),
        ) else {
            return Ok(());
        };

        // Check if already seeded
        if db::get_oidc_provider_by_slug(pool, "legacy-oidc")
            .await
            .is_ok()
        {
            return Ok(());
        }

        let encrypted_secret = self.encrypt_secret(client_secret)?;

        db::create_oidc_provider(
            pool,
            db::CreateOidcProviderParams {
                slug: "legacy-oidc",
                display_name: "SSO Login",
                icon_hint: Some("key"),
                provider_type: "custom",
                issuer_url: Some(issuer_url),
                authorization_url: None,
                token_url: None,
                userinfo_url: None,
                client_id,
                client_secret_encrypted: &encrypted_secret,
                scopes: "openid profile email",
                created_by: None,
            },
        )
        .await?;

        // Enable OIDC in auth methods
        let mut methods = db::get_auth_methods_allowed(pool).await?;
        methods.oidc = true;
        db::set_auth_methods_allowed(pool, &methods, None).await?;

        info!("Seeded legacy OIDC provider from environment variables");
        Ok(())
    }
}

/// GitHub preset configuration.
pub struct GitHubPreset;

impl GitHubPreset {
    pub const SLUG: &'static str = "github";
    pub const DISPLAY_NAME: &'static str = "GitHub";
    pub const ICON_HINT: &'static str = "github";
    pub const AUTHORIZATION_URL: &'static str = "https://github.com/login/oauth/authorize";
    pub const TOKEN_URL: &'static str = "https://github.com/login/oauth/access_token";
    pub const USERINFO_URL: &'static str = "https://api.github.com/user";
    pub const SCOPES: &'static str = "read:user user:email";
}

/// Google preset configuration.
pub struct GooglePreset;

impl GooglePreset {
    pub const SLUG: &'static str = "google";
    pub const DISPLAY_NAME: &'static str = "Google";
    pub const ICON_HINT: &'static str = "chrome";
    pub const ISSUER_URL: &'static str = "https://accounts.google.com";
    pub const SCOPES: &'static str = "openid profile email";
}
