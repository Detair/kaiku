//! WebSocket connection handling and client message dispatch.
//!
//! Contains the HTTP upgrade entry point (`handler`), the per-connection
//! socket loop (`handle_socket`), the Redis pub/sub forwarder (`handle_pubsub`),
//! and the `ClientEvent` dispatch logic (`handle_client_message`).

use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket};
use axum::extract::{ConnectInfo, State, WebSocketUpgrade};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::Extension;
use fred::prelude::*;
use futures::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use super::access::{
    AccessCheckFailed, AdminSubscription, ChannelScope, OwnedVoicePeer, SocketAccess,
    SubscribeCommit,
};
use super::connection_limit::{ConnectionPermit, TOO_MANY_CONNECTIONS};
use super::events::{
    broadcast_to_channel, channels, ClientEvent, ClientMessageState, OutboundMsg, ServerEvent,
};
use super::presence_audience::{
    self as audience_mod, Audience, AudienceCtx, AudiencePending, PresenceState, ReloadMode,
};
use crate::api::AppState;
use crate::auth::jwt;
use crate::db;
use crate::presence::connections::stored_presence_sql;
use crate::social::block_cache;
use crate::util::keep_running;

/// Minimum interval between activity updates (10 seconds).
const ACTIVITY_UPDATE_INTERVAL: Duration = Duration::from_secs(10);

/// WebSocket protocol header name for authentication.
const WS_PROTOCOL_PREFIX: &str = "access_token.";

/// Capacity of the per-socket outbound queue. Sized to absorb normal bursts;
/// a full queue closes the socket with 1013 so the client resyncs.
const OUTBOUND_QUEUE_CAPACITY: usize = 256;

/// How long a new socket waits for its pub/sub subscriptions before giving up
/// with close code 1011.
const PUBSUB_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// Upper bound for flushing a Close frame to the client before the socket is
/// torn down.
pub(super) const CLOSE_FLUSH_TIMEOUT: Duration = Duration::from_secs(1);

/// How long a post-connect socket may take to send its `Authenticate` frame.
const AUTH_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

/// Close code: authentication rejected (policy violation).
const CLOSE_POLICY_VIOLATION: u16 = 1008;

/// Error code sent before closing a socket whose user must change their
/// password first.
const PASSWORD_CHANGE_REQUIRED: &str = "PASSWORD_CHANGE_REQUIRED";

/// Error code (and close reason) for a socket whose session has ended.
const SESSION_REVOKED: &str = "SESSION_REVOKED";

/// Error code for a socket refused because the account is banned.
const ACCOUNT_BANNED: &str = "ACCOUNT_BANNED";

/// Close code: server-side event pipeline failed; reconnect and catch up.
const CLOSE_INTERNAL_ERROR: u16 = 1011;

/// Close code: client too slow, try again later; reconnect and catch up.
const CLOSE_TRY_AGAIN_LATER: u16 = 1013;

/// How long the pub/sub forwarder waits for room in a full outbound queue
/// before treating the client as too slow (close 1013). Short bursts such as
/// the presence snapshot drain well within this.
const SLOW_CLIENT_SEND_TIMEOUT: Duration = Duration::from_secs(1);

/// Broadcast buffer of each socket's own pub/sub subscriber client (fred's
/// default is 32). The subscriber sees every `channel:*` message server-wide,
/// so the buffer must absorb ordinary traffic while the forwarder waits up to
/// [`SLOW_CLIENT_SEND_TIMEOUT`] for a busy client; overflowing it ends the
/// pipeline with `Lagged` (close 1011).
const SUBSCRIBER_BROADCAST_CAPACITY: usize = 1024;

/// Close reason sent with 1011/1013: the client should reconnect and resync.
const CLOSE_REASON_RESYNC: &str = "RESYNC";

/// Close code: the server is restarting; reconnect (with backoff) and catch
/// up. Clients treat every close code except 1008 as "reconnect" (C11).
pub(super) const CLOSE_SERVICE_RESTART: u16 = 1012;

/// Close reason sent with [`CLOSE_SERVICE_RESTART`].
pub(super) const CLOSE_REASON_RESTART: &str = "SERVER_RESTART";

/// Most `subscribe` checks in a row when access epochs keep moving.
const SUBSCRIBE_ATTEMPTS: usize = 4;

/// Extra per-socket delay on top of `access::WAKE_DEBOUNCE` (random, fixed
/// per socket): 150–250 ms from a bump to an idle socket's revalidation.
const WAKE_DEBOUNCE_JITTER: Duration = Duration::from_millis(100);

/// After a failing revalidation recovered with dropped events, the socket
/// closes (1011 `RESYNC`) at a random moment within this window, so a
/// database blip does not make every client reconnect at once.
const RESYNC_CLOSE_SPREAD: Duration = Duration::from_secs(3);

/// Extract JWT token from Sec-WebSocket-Protocol header.
///
/// Expected format: `access_token.<jwt_token>`
///
/// Returns `None` if the header is missing or malformed.
fn extract_token_from_protocol(headers: &HeaderMap) -> Option<String> {
    headers
        .get("sec-websocket-protocol")
        .and_then(|h| h.to_str().ok())
        .and_then(|protocols| {
            // The header may contain multiple protocols separated by commas
            protocols
                .split(',')
                .map(str::trim)
                .find(|p| p.starts_with(WS_PROTOCOL_PREFIX))
                .map(|p| p[WS_PROTOCOL_PREFIX.len()..].to_string())
        })
}

/// Build a plain-text HTTP error response without panicking.
///
/// Falls back to a 500 Internal Server Error if building the requested
/// status fails (which cannot happen with hardcoded status codes, but
/// avoids any `.expect` in the hot path).
fn error_response(status: u16, body: &'static str) -> Response {
    Response::builder()
        .status(status)
        .body(body.into())
        .unwrap_or_else(|_| {
            Response::builder()
                .status(500)
                .body("Internal Server Error".into())
                .expect("fallback response builder")
        })
}

/// WebSocket upgrade handler.
///
/// Supports two authentication methods (dual-auth for transition period):
///
/// 1. **Header-based** (legacy): Client sends `Sec-WebSocket-Protocol: access_token.<jwt_token>`.
///    Token is validated before upgrade; server responds with `Sec-WebSocket-Protocol:
///    access_token`.
///
/// 2. **Post-connect** (new): Client connects without a token header. After upgrade the server
///    waits up to 5 seconds for an `Authenticate` frame carrying the JWT.  On success the normal
///    socket loop starts.
#[tracing::instrument(skip(ws, state, headers, connect_info))]
pub async fn handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    connect_info: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
) -> Response {
    // Concurrent connections per client IP are capped before anything else
    // (no upgrade, no socket task, no Valkey subscriber).
    let ip_key = state
        .ws_connections
        .client_ip_key(&headers, connect_info.as_ref().map(|Extension(ci)| ci));
    let Some(ip_permit) = state.ws_connections.try_acquire_ip(ip_key) else {
        connection_refused(Refusal::PerAddress, state.ws_connections.limits().per_ip);
        return error_response(429, TOO_MANY_CONNECTIONS);
    };

    // Try header-based auth first (backwards compatible)
    if let Some(token) = extract_token_from_protocol(&headers) {
        let claims = match jwt::validate_access_token(&token, &state.config.jwt_public_key) {
            Ok(claims) => claims,
            Err(e) => {
                warn!("Header-based WS auth failed: {}", e);
                return error_response(401, "Invalid token");
            }
        };

        let user_id = match Uuid::parse_str(&claims.sub) {
            Ok(id) => id,
            Err(_) => {
                return error_response(401, "Invalid user ID in token");
            }
        };

        // The committed session row decides (B.4 rev 5): no `sid`, an
        // unknown, ended or expired session, or another user's session is
        // refused; a database outage answers 503.
        match check_session(&state, claims.sid.as_deref(), user_id).await {
            SessionCheck::Active => {}
            SessionCheck::Revoked => return error_response(401, "Session revoked"),
            SessionCheck::Unavailable => {
                return axum::response::IntoResponse::into_response(
                    crate::auth::AuthError::ServiceUnavailable,
                );
            }
        }

        // Verify the user still exists, is not banned and has no pending
        // forced password change. Bounded like the frame path, so a stalled
        // database answers 503 instead of holding the upgrade open.
        match bounded_lookup(AUTH_FRAME_TIMEOUT, account_status(&state, user_id)).await {
            Ok(AccountStatus::Active) => {}
            Ok(AccountStatus::Banned) => {
                return error_response(403, ACCOUNT_BANNED);
            }
            Ok(AccountStatus::PasswordChangeRequired) => {
                return error_response(403, PASSWORD_CHANGE_REQUIRED);
            }
            Ok(AccountStatus::Missing) => {
                return error_response(401, "User not found");
            }
            Err(e) => {
                warn!("Database error during WS auth: {}", e);
                // The shared JSON 503 body, like a denylist outage.
                return axum::response::IntoResponse::into_response(
                    crate::auth::AuthError::ServiceUnavailable,
                );
            }
        }
        let session_id = claims.sid.as_deref().and_then(|sid| sid.parse().ok());

        let Some(user_permit) = state.ws_connections.try_acquire_user(user_id) else {
            connection_refused(Refusal::PerAccount, state.ws_connections.limits().per_user);
            return error_response(429, TOO_MANY_CONNECTIONS);
        };
        let permits = [ip_permit, user_permit];

        // Respond with the protocol to confirm (required for WebSocket handshake)
        return ws
            .protocols(["access_token"])
            .max_message_size(MAX_INBOUND_MESSAGE)
            .max_frame_size(MAX_INBOUND_MESSAGE)
            .on_upgrade(move |socket| async move {
                handle_socket(socket, state, user_id, session_id).await;
                // The slots are held for the socket's whole life.
                drop(permits);
            });
    }

    // No header token — accept upgrade, authenticate via first frame
    ws.max_message_size(MAX_INBOUND_MESSAGE)
        .max_frame_size(MAX_INBOUND_MESSAGE)
        .on_upgrade(move |socket| handle_post_connect_auth(socket, state, ip_permit))
}

/// Largest inbound WebSocket message, and frame: a single frame may carry a
/// whole message (large voice session descriptions arrive as one frame).
/// The read buffer of a socket holds at most one message either way.
const MAX_INBOUND_MESSAGE: usize = 256 * 1024;

/// Why a connection was refused before it became a socket task.
#[derive(Clone, Copy)]
enum Refusal {
    /// The client address already holds its share of sockets.
    PerAddress,
    /// The account already holds its share of sockets.
    PerAccount,
}

/// Count a refused connection and say so in the log.
///
/// At most one line a minute per reason, with the number refused since the
/// last line, so that a reconnect loop cannot flood the log. The line names
/// the reason and the limit only (nothing a client controls, no address):
/// with a reverse proxy that is not listed in `RATE_LIMIT_TRUSTED_PROXIES`,
/// "per address" means every client shares the proxy's address.
fn connection_refused(refusal: Refusal, limit: usize) {
    use std::sync::atomic::{AtomicU64, Ordering};
    const EVERY_SECS: u64 = 60;
    /// (unix second of the last line + 1, refusals since then) per reason.
    static LOGGED: [(AtomicU64, AtomicU64); 2] = [
        (AtomicU64::new(0), AtomicU64::new(0)),
        (AtomicU64::new(0), AtomicU64::new(0)),
    ];

    let (reason, slot) = match refusal {
        Refusal::PerAddress => ("per_address_limit", &LOGGED[0]),
        Refusal::PerAccount => ("per_account_limit", &LOGGED[1]),
    };
    crate::observability::metrics::record_ws_refused(reason);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
        + 1;
    let refused = slot.1.fetch_add(1, Ordering::Relaxed) + 1;
    let last = slot.0.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= EVERY_SECS
        && slot
            .0
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        slot.1.fetch_sub(refused, Ordering::Relaxed);
        info!(
            reason,
            limit, refused, "WebSocket connections refused: connection limit reached"
        );
    }
}

/// Handle post-connect authentication: wait for an `Authenticate` frame,
/// then hand off to the normal socket loop on success.
async fn handle_post_connect_auth(socket: WebSocket, state: AppState, ip_permit: ConnectionPermit) {
    let (ws_sender, mut ws_receiver) = socket.split();

    // The 5 s budget covers receiving the Authenticate frame only; validating
    // it (session denylist, account status lookup) runs afterwards on its own
    // 5 s budget, and running out of that one closes with 1013 like a Valkey
    // outage. A server shutdown meanwhile closes with 1012.
    let shutdown = state.ws_connections.shutdown_token();
    let waited = tokio::select! {
        waited = tokio::time::timeout(AUTH_FRAME_TIMEOUT, wait_for_auth_frame(&mut ws_receiver)) => waited,
        () = shutdown.cancelled() => {
            close_pre_auth(ws_sender, CLOSE_SERVICE_RESTART, CLOSE_REASON_RESTART).await;
            return;
        }
    };
    let received = match waited {
        Ok(Ok(token)) => {
            let validating =
                tokio::time::timeout(AUTH_FRAME_TIMEOUT, validate_auth_token(&state, &token));
            let Some(validated) = shutdown.run_until_cancelled(validating).await else {
                close_pre_auth(ws_sender, CLOSE_SERVICE_RESTART, CLOSE_REASON_RESTART).await;
                return;
            };
            Ok(validated.unwrap_or(Err(AuthFrameError::Unavailable)))
        }
        Ok(Err(e)) => Ok(Err(e)),
        Err(elapsed) => Err(elapsed),
    };
    let (user_id, session_id) = match received {
        Ok(Ok(authed)) => authed,
        Ok(Err(AuthFrameError::Refused(refusal))) => {
            debug!("Post-connect auth refused: {}", refusal.code);
            refuse_auth(ws_sender, refusal).await;
            return;
        }
        Ok(Err(AuthFrameError::Unavailable)) => {
            debug!("Post-connect auth refused: session or account check unavailable");
            close_pre_auth(ws_sender, CLOSE_TRY_AGAIN_LATER, "service unavailable").await;
            return;
        }
        Ok(Err(AuthFrameError::Failed(reason))) => {
            warn!("Post-connect auth failed: {}", reason);
            close_pre_auth(ws_sender, CLOSE_POLICY_VIOLATION, "authentication failed").await;
            return;
        }
        Err(_) => {
            warn!("Post-connect auth timeout");
            let mut ws_sender = ws_sender;
            let _ = ws_sender.close().await;
            return;
        }
    };

    // The user's connection cap: refused before the socket task and its
    // Valkey subscriber are set up.
    let Some(user_permit) = state.ws_connections.try_acquire_user(user_id) else {
        connection_refused(Refusal::PerAccount, state.ws_connections.limits().per_user);
        close_pre_auth(ws_sender, CLOSE_TRY_AGAIN_LATER, TOO_MANY_CONNECTIONS).await;
        return;
    };

    // Reassemble the socket and continue with normal handler
    let socket = ws_sender
        .reunite(ws_receiver)
        .expect("reunite should never fail for same socket");
    handle_socket(socket, state, user_id, session_id).await;
    // The slots are held for the socket's whole life.
    drop((ip_permit, user_permit));
}

/// Run a database lookup under `budget`. Running out of time is reported as
/// [`sqlx::Error::PoolTimedOut`], which callers already treat as "database
/// unavailable".
async fn bounded_lookup<T>(
    budget: Duration,
    lookup: impl std::future::Future<Output = Result<T, sqlx::Error>>,
) -> Result<T, sqlx::Error> {
    tokio::time::timeout(budget, lookup)
        .await
        .unwrap_or(Err(sqlx::Error::PoolTimedOut))
}

/// Whether an authenticated user may open a socket.
enum AccountStatus {
    Active,
    Banned,
    PasswordChangeRequired,
    /// The user does not exist.
    Missing,
}

/// Look up whether a user may connect: exists, is not banned (C25) and has no
/// pending forced password change (C4).
async fn account_status(state: &AppState, user_id: Uuid) -> Result<AccountStatus, sqlx::Error> {
    let row: Option<(bool, bool)> = sqlx::query_as(
        "SELECT must_change_password,
                EXISTS(SELECT 1 FROM global_bans gb
                       WHERE gb.user_id = users.id
                         AND (gb.expires_at IS NULL OR gb.expires_at > NOW()))
         FROM users WHERE id = $1",
    )
    .bind(user_id)
    .fetch_optional(&state.db)
    .await?;
    Ok(match row {
        None => AccountStatus::Missing,
        Some((_, true)) => AccountStatus::Banned,
        Some((true, false)) => AccountStatus::PasswordChangeRequired,
        Some((false, false)) => AccountStatus::Active,
    })
}

/// An auth refusal that is reported to the client: an `error` event with
/// `code`, then close 1008 with `code` as the reason.
struct AuthRefusal {
    code: &'static str,
    message: &'static str,
}

const REFUSE_PASSWORD_CHANGE: AuthRefusal = AuthRefusal {
    code: PASSWORD_CHANGE_REQUIRED,
    message: "You must change your password before connecting",
};

const REFUSE_SESSION_REVOKED: AuthRefusal = AuthRefusal {
    code: SESSION_REVOKED,
    message: "This session has ended; sign in again",
};

const REFUSE_ACCOUNT_BANNED: AuthRefusal = AuthRefusal {
    code: ACCOUNT_BANNED,
    message: "This account has been banned",
};

/// Why post-connect authentication did not produce a user.
enum AuthFrameError {
    /// Refused with an error event and close 1008 (C11: refresh, then login).
    Refused(AuthRefusal),
    /// The session could not be checked (Valkey unavailable) or validation
    /// ran out of time: close 1013 so the client retries later.
    Unavailable,
    /// Any other failure; the socket is simply closed.
    Failed(String),
}

impl From<String> for AuthFrameError {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

/// Close a pre-auth socket with `code`, bounded by [`CLOSE_FLUSH_TIMEOUT`].
async fn close_pre_auth(
    mut ws_sender: futures::stream::SplitSink<WebSocket, Message>,
    code: u16,
    reason: &'static str,
) {
    let close = ws_sender.send(Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    })));
    let _ = tokio::time::timeout(CLOSE_FLUSH_TIMEOUT, close).await;
}

/// Tell a pre-auth socket why it is refused, then close it with 1008. Both
/// sends together are bounded by [`CLOSE_FLUSH_TIMEOUT`] so a stalled client
/// cannot hold the task.
async fn refuse_auth(
    mut ws_sender: futures::stream::SplitSink<WebSocket, Message>,
    refusal: AuthRefusal,
) {
    let event = ServerEvent::Error {
        code: refusal.code.to_string(),
        message: refusal.message.to_string(),
    };
    let refuse = async {
        if let Ok(json) = serde_json::to_string(&event) {
            ws_sender.send(Message::Text(json.into())).await?;
        }
        ws_sender
            .send(Message::Close(Some(CloseFrame {
                code: CLOSE_POLICY_VIOLATION,
                reason: refusal.code.into(),
            })))
            .await
    };
    let _ = tokio::time::timeout(CLOSE_FLUSH_TIMEOUT, refuse).await;
}

/// Read frames until an `Authenticate` event arrives and return its token.
async fn wait_for_auth_frame(
    receiver: &mut futures::stream::SplitStream<WebSocket>,
) -> Result<String, AuthFrameError> {
    while let Some(msg) = receiver.next().await {
        match msg {
            Ok(Message::Text(text)) => match serde_json::from_str::<ClientEvent>(&text) {
                Ok(ClientEvent::Authenticate { token }) => return Ok(token),
                Ok(_) => {
                    // Ignore non-Authenticate events during pre-auth
                }
                Err(e) => {
                    return Err(format!("Invalid event: {e}").into());
                }
            },
            Ok(Message::Close(_)) => {
                return Err("Connection closed before authentication".to_string().into());
            }
            Ok(_) => {} // Ignore binary, ping, pong
            Err(e) => {
                return Err(format!("WebSocket error: {e}").into());
            }
        }
    }
    Err("Connection closed before authentication".to_string().into())
}

/// Validate a post-connect `Authenticate` token: signature, session denylist
/// (fail closed, see [`check_session`]) and user state.
///
/// Returns the user and the token's session id (`sid`).
async fn validate_auth_token(
    state: &AppState,
    token: &str,
) -> Result<(Uuid, Option<Uuid>), AuthFrameError> {
    let claims = jwt::validate_access_token(token, &state.config.jwt_public_key)
        .map_err(|e| format!("Invalid token: {e}"))?;

    let user_id =
        Uuid::parse_str(&claims.sub).map_err(|_| "Invalid user ID in token".to_string())?;

    // The committed session row decides (B.4 rev 5).
    match check_session(state, claims.sid.as_deref(), user_id).await {
        SessionCheck::Active => {}
        SessionCheck::Revoked => return Err(AuthFrameError::Refused(REFUSE_SESSION_REVOKED)),
        SessionCheck::Unavailable => return Err(AuthFrameError::Unavailable),
    }
    let session_id = claims.sid.as_deref().and_then(|sid| sid.parse().ok());

    // Verify the user exists, is not banned and has no pending forced
    // password change.
    match account_status(state, user_id).await {
        Ok(AccountStatus::Active) => Ok((user_id, session_id)),
        Ok(AccountStatus::Banned) => Err(AuthFrameError::Refused(REFUSE_ACCOUNT_BANNED)),
        Ok(AccountStatus::PasswordChangeRequired) => {
            Err(AuthFrameError::Refused(REFUSE_PASSWORD_CHANGE))
        }
        Ok(AccountStatus::Missing) => Err("User not found".to_string().into()),
        // A database outage is not an auth problem: close 1013 so the client
        // reconnects later instead of signing out.
        Err(e) => {
            warn!("Database error during WS frame auth: {}", e);
            Err(AuthFrameError::Unavailable)
        }
    }
}

/// Outcome of the session check during WebSocket auth and re-checks.
enum SessionCheck {
    Active,
    Revoked,
    /// The database errored or did not answer in time.
    Unavailable,
}

/// The committed-session check (B.4 rev 5): a denylist hit rejects at
/// once; a miss or an unreachable denylist is skipped; then the session row
/// must be live and belong to `user_id`. A token without `sid` is refused.
/// Bounded by [`AUTH_FRAME_TIMEOUT`]; a database error or timeout is
/// [`SessionCheck::Unavailable`] (close 1013 / 503).
async fn check_session(state: &AppState, sid: Option<&str>, user_id: Uuid) -> SessionCheck {
    let Some(sid) = sid.and_then(|s| s.parse::<Uuid>().ok()) else {
        return SessionCheck::Revoked;
    };
    if crate::auth::session_check::denylist(&state.redis, sid).await
        == crate::auth::session_check::Denylist::Hit
    {
        return SessionCheck::Revoked;
    }
    let live = crate::auth::session_check::is_live_for_user(&state.db, sid, user_id);
    match tokio::time::timeout(AUTH_FRAME_TIMEOUT, live).await {
        Ok(Ok(true)) => SessionCheck::Active,
        Ok(Ok(false)) => SessionCheck::Revoked,
        Ok(Err(_)) | Err(_) => SessionCheck::Unavailable,
    }
}

/// What a socket gives back when it ends.
#[derive(Clone)]
struct SocketResources {
    state: AppState,
    user_id: Uuid,
    socket_id: Uuid,
    tx: mpsc::Sender<OutboundMsg>,
    subscriber: Client,
    sender: tokio::task::AbortHandle,
    pubsub: tokio::task::AbortHandle,
    /// Whether the socket counts as a device for presence.
    presence_registered: bool,
}

impl SocketResources {
    async fn release(self) {
        let Self {
            state, user_id, tx, ..
        } = self;
        self.pubsub.abort();
        self.sender.abort();
        // Close the subscriber connection on every path (including ConnectFailed
        // and setup failures); bounded so a hung Valkey cannot hold the task.
        let _ = tokio::time::timeout(CLOSE_FLUSH_TIMEOUT, self.subscriber.quit()).await;

        // Remove this device from the user's presence first (bounded by the
        // Valkey command timeout); the last one announces `offline`.
        if self.presence_registered {
            presence_socket_down(&state, user_id, self.socket_id).await;
        }

        // Voice rate-limit buckets are freed by the leave below when this socket
        // held the seat; another socket of the user keeps its buckets.

        // Remove this socket's voice peer so the room never keeps a ghost
        // participant. Runs after this socket's presence entry was removed above.
        crate::voice::leave::leave_voice_on_socket_close(
            &state.sfu,
            &state.db,
            user_id,
            &tx,
            state.screen_share_limiter.as_ref(),
        )
        .await;

        // A caller whose last socket closed cannot be reached: cancel their
        // ringing DM calls after a grace period (see `caller_socket_closed`).
        // Runs after the subscriber quit, so this socket no longer counts as open.
        if crate::voice::call_service::may_have_ringing_calls(&state.redis, user_id).await {
            let calls = crate::voice::call_service::CallService::for_state(&state);
            tokio::spawn(async move {
                if let Err(e) =
                    crate::voice::call_service::caller_socket_closed(&calls, user_id).await
                {
                    warn!("Failed to cancel ringing calls on disconnect: {}", e);
                }
            });
        }

        info!("WebSocket disconnected: user={}", user_id);
        crate::observability::metrics::record_ws_disconnect();
    }
}

/// Releases the resources of a socket exactly once: with [`Self::release`]
/// at its regular end, or on drop when its task panicked.
struct SocketGuard(Option<SocketResources>);

impl SocketGuard {
    async fn release(mut self) {
        if let Some(resources) = self.0.take() {
            resources.release().await;
        }
    }
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        if let Some(resources) = self.0.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(resources.release());
            }
        }
    }
}

/// Handle WebSocket connection.
///
/// `session_id` is the `sid` of the token the socket authenticated with; the
/// socket closes with 1008 when that session ends (C25).
async fn handle_socket(
    socket: WebSocket,
    state: AppState,
    user_id: Uuid,
    session_id: Option<Uuid>,
) {
    use futures::stream::{SplitSink, SplitStream};
    let (mut ws_sender, mut ws_receiver): (SplitSink<WebSocket, Message>, SplitStream<WebSocket>) =
        socket.split();

    // Channel for sending messages to the WebSocket
    let (tx, mut rx) = mpsc::channel::<OutboundMsg>(OUTBOUND_QUEUE_CAPACITY);

    // Requested and allowed channels, fenced by access epochs (`ws::access`).
    // The session matters for the admin event stream: an elevation belongs
    // to one session.
    let access = SocketAccess::for_session(user_id, session_id, state.db.clone());

    // This socket's member in the user's presence set (registered once the
    // socket is fully set up, see `presence_socket_up`).
    let socket_id = Uuid::now_v7();

    info!("WebSocket connected: user={}", user_id);
    crate::observability::metrics::record_ws_connect();

    // Spawn task to forward events to WebSocket. What an event needs in
    // order to be written (see `OutboundMsg`) is decided here, when its frame
    // is written, so an access change also stops events queued before it.
    let sender_access = access.clone();
    let sender_state = state.clone();
    let own_queue = tx.downgrade();
    let mut sender_handle: tokio::task::JoinHandle<()> = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let send_result = match msg {
                OutboundMsg::Event(event) => write_event(&mut ws_sender, &event).await,
                OutboundMsg::Channel { channel_id, event } => {
                    crate::ws::test_hooks::before_channel_write(user_id).await;
                    if !sender_access.admit(channel_id).await {
                        continue;
                    }
                    write_event(&mut ws_sender, &event).await
                }
                OutboundMsg::ChannelBound { channel_id, event } => {
                    crate::ws::test_hooks::before_channel_write(user_id).await;
                    if !sender_access.admit_bound(channel_id).await {
                        continue;
                    }
                    write_event(&mut ws_sender, &event).await
                }
                OutboundMsg::Guild { guild_id, event } => {
                    crate::ws::test_hooks::before_feed_write(user_id).await;
                    if !sender_access.admit_guild(guild_id).await {
                        continue;
                    }
                    write_event(&mut ws_sender, &event).await
                }
                OutboundMsg::Voice { channel_id, event } => {
                    // Room content only while this socket owns the peer in
                    // that room (in memory) and its authorization for the
                    // room is current (epochs; a database check only after
                    // one moved).
                    crate::ws::test_hooks::before_channel_write(user_id).await;
                    let owned = match own_queue.upgrade() {
                        Some(own) => {
                            owned_voice_peer(&sender_state.sfu, user_id, Some(channel_id), &own)
                                .await
                        }
                        None => None,
                    };
                    if !sender_access.admit_voice(owned.as_ref()).await {
                        continue;
                    }
                    write_event(&mut ws_sender, &event).await
                }
                OutboundMsg::Admin(event) => {
                    crate::ws::test_hooks::before_feed_write(user_id).await;
                    if !sender_access.admit_admin().await {
                        continue;
                    }
                    write_event(&mut ws_sender, &event).await
                }
                OutboundMsg::Ping => ws_sender.send(Message::Ping(vec![].into())).await,
                OutboundMsg::Close { code, reason } => {
                    let frame = CloseFrame {
                        code,
                        reason: reason.into(),
                    };
                    let _ = ws_sender.send(Message::Close(Some(frame))).await;
                    break;
                }
            };
            if send_result.is_err() {
                break;
            }
        }
    });

    // A server shutdown interrupts every step of the setup below (reads,
    // the subscription barrier, the first snapshot): the socket then skips
    // what is left, sends Close 1012 and runs the normal cleanup. `None` from
    // `run_until_cancelled` is that case; the reads fall back to empty.
    let shutdown = state.ws_connections.shutdown_token();
    let cancelled = || sqlx::Error::PoolClosed;

    // Presence peers (friends, then members of the user's servers; capped):
    // the socket subscribes to their presence and gets their snapshot.
    let presence_peer_ids = match shutdown
        .run_until_cancelled(audience_mod::get_presence_peers(&state.db, user_id))
        .await
        .unwrap_or_else(|| Err(cancelled()))
    {
        Ok(peers) => {
            debug!(
                "User {} has {} presence peers for presence subscriptions",
                user_id,
                peers.len()
            );
            peers
        }
        Err(e) => {
            warn!("Failed to fetch presence peers for user {}: {}", user_id, e);
            Vec::new()
        }
    };

    // Fetch user's guild IDs for guild event subscriptions
    let guild_ids = match shutdown
        .run_until_cancelled(db::get_user_guild_ids(&state.db, user_id))
        .await
        .unwrap_or_else(|| Err(cancelled()))
    {
        Ok(guilds) => {
            debug!(
                "User {} is member of {} guilds for event subscriptions",
                user_id,
                guilds.len()
            );
            guilds
        }
        Err(e) => {
            warn!("Failed to fetch guilds for user {}: {}", user_id, e);
            Vec::new()
        }
    };

    // Load block sets for event filtering
    let blocked_ids = match shutdown
        .run_until_cancelled(block_cache::load_blocked_users(
            &state.db,
            &state.redis,
            user_id,
        ))
        .await
        .unwrap_or_else(|| Err(cancelled().into()))
    {
        Ok(ids) => {
            debug!("User {} has blocked {} users", user_id, ids.len());
            ids
        }
        Err(e) => {
            warn!("Failed to load blocked users for {}: {}", user_id, e);
            HashSet::new()
        }
    };
    let blocked_by_ids = match shutdown
        .run_until_cancelled(block_cache::load_blocked_by(
            &state.db,
            &state.redis,
            user_id,
        ))
        .await
        .unwrap_or_else(|| Err(cancelled().into()))
    {
        Ok(ids) => {
            debug!("User {} is blocked by {} users", user_id, ids.len());
            ids
        }
        Err(e) => {
            warn!("Failed to load blocked-by for {}: {}", user_id, e);
            HashSet::new()
        }
    };

    let blocked_set: HashSet<Uuid> = blocked_ids.union(&blocked_by_ids).copied().collect();
    let blocked_users: Arc<tokio::sync::RwLock<HashSet<Uuid>>> =
        Arc::new(tokio::sync::RwLock::new(blocked_set.clone()));

    let _ = shutdown
        .run_until_cancelled(crate::ws::test_hooks::after_audience_read(user_id))
        .await;

    // Presence audience (authorization and delivery state under one lock;
    // see `presence_audience`).
    let presence = PresenceState::new(Audience::new(&presence_peer_ids, blocked_set), &guild_ids);
    let (audience_tx, mut audience_rx) = mpsc::channel::<()>(1);
    let audience_wake = audience_tx.clone();
    let audience_pending: Arc<std::sync::Mutex<AudiencePending>> = Arc::default();

    // Spawn task to handle Redis pub/sub. The socket owns the subscriber client
    // so cleanup can `QUIT` it: fred keeps the connection (and its
    // subscriptions) alive after the last handle is dropped.
    let subscriber = new_subscriber_client(&state.redis);
    let (ready_tx, ready_rx) = oneshot::channel();
    let (start_tx, start_rx) = oneshot::channel();
    let mut pubsub_handle: tokio::task::JoinHandle<PubsubExit> = tokio::spawn(handle_pubsub(
        subscriber.clone(),
        HandlePubsubParams {
            tx: tx.clone(),
            access: access.clone(),
            blocked_users: blocked_users.clone(),
            user_id,
            session_id,
            presence_peer_ids: presence_peer_ids.clone(),
            guild_ids,
            presence: presence.clone(),
            audience_tx,
            audience_pending: audience_pending.clone(),
        },
        ready_tx,
        start_rx,
    ));
    let mut guard = SocketGuard(Some(SocketResources {
        state: state.clone(),
        user_id,
        socket_id,
        tx: tx.clone(),
        subscriber: subscriber.clone(),
        sender: sender_handle.abort_handle(),
        pubsub: pubsub_handle.abort_handle(),
        presence_registered: false,
    }));

    // `Ready` promises that the socket's subscriptions are live, so wait for
    // the pub/sub task before announcing it.
    // Why the socket ends, if that warrants a Close frame (see `close_code`).
    let mut exit: Option<PubsubExit> = None;

    match shutdown
        .run_until_cancelled(tokio::time::timeout(PUBSUB_READY_TIMEOUT, ready_rx))
        .await
    {
        None => exit = Some(PubsubExit::ServerShutdown),
        Some(Ok(Ok(()))) => {}
        Some(Ok(Err(_))) => {
            // The pub/sub task returned before `ready`: keep its real reason.
            let reason = (&mut pubsub_handle)
                .await
                .unwrap_or(PubsubExit::StreamEnded);
            warn!(
                "Pub/sub pipeline failed before ready ({:?}): user={}",
                reason, user_id
            );
            exit = Some(reason);
        }
        Some(Err(_)) => {
            warn!("Pub/sub pipeline not ready in time: user={}", user_id);
            exit = Some(PubsubExit::SubscribeFailed);
        }
    }

    let ctx = AudienceCtx {
        state: &state,
        user_id,
        subscriber: &subscriber,
        presence: &presence,
        blocked_users: &blocked_users,
        tx: &tx,
        pending: &audience_pending,
    };
    if exit.is_none() {
        // The rest of the setup; `Some(reason)` ends the socket (no `Ready`
        // unless it was already queued).
        let finish_setup = async {
            // The session may have ended, or the account been banned, between
            // authentication and the moment the subscriptions went live (the
            // notice would have been missed): check both once more before
            // announcing `Ready`. The denylist check fails closed like the
            // authentication check: an unreachable denylist closes with 1013.
            let sid = session_id.map(|sid| sid.to_string());
            let refusal = match check_session(&state, sid.as_deref(), user_id).await {
                SessionCheck::Revoked => {
                    Some((session_revoked_event(), PubsubExit::SessionRevoked))
                }
                SessionCheck::Unavailable => {
                    return Some(PubsubExit::SessionCheckUnavailable);
                }
                SessionCheck::Active => {
                    match tokio::time::timeout(AUTH_FRAME_TIMEOUT, account_status(&state, user_id))
                        .await
                    {
                        Ok(Ok(AccountStatus::Banned)) => {
                            Some((account_banned_event(), PubsubExit::AccountBanned))
                        }
                        Ok(Ok(AccountStatus::Missing)) => {
                            Some((session_revoked_event(), PubsubExit::SessionRevoked))
                        }
                        // Pending password change cannot appear after a
                        // successful handshake; a DB error or timeout keeps
                        // the handshake's verdict.
                        Ok(
                            Ok(AccountStatus::Active | AccountStatus::PasswordChangeRequired)
                            | Err(_),
                        )
                        | Err(_) => None,
                    }
                }
            };
            if let Some((event, reason)) = refusal {
                return Some(match send_outbound(&tx, event).await {
                    Ok(()) => reason,
                    Err(err) => err.into(),
                });
            }

            // Peers, servers and block sets were read before the
            // subscriptions went live; a change in between published a notice
            // this socket never saw. Revalidate them now, before anything is
            // forwarded or the snapshot is built (a database error closes
            // with 1011 so the client reconnects).
            match audience_mod::refresh_full(&ctx, ReloadMode::Initial).await {
                Ok(true) => {}
                Ok(false) => return Some(PubsubExit::SubscribeFailed),
                Err(reason) => return Some(reason),
            }

            // On a setup failure there is no `Ready`; the socket is closed
            // below.
            if let Err(err) = send_ready(user_id, &tx, start_tx).await {
                return Some(err.into());
            }
            // The forwarder runs from here on (fences need it): the connect
            // snapshot.
            let peers: Vec<Uuid> = presence
                .audience
                .lock()
                .await
                .peers
                .iter()
                .copied()
                .collect();
            audience_mod::send_states(&ctx, &peers).await.err()
        };
        exit = shutdown
            .run_until_cancelled(finish_setup)
            .await
            .unwrap_or(Some(PubsubExit::ServerShutdown));
    }
    drop(presence_peer_ids);

    // Only a fully set up socket counts as a device for presence.
    let mut announce_pending = if exit.is_none() {
        if let Some(resources) = guard.0.as_mut() {
            resources.presence_registered = true;
        }
        presence_socket_up(&state, user_id, socket_id).await
    } else {
        false
    };

    if exit.is_none() {
        // Per-connection mutable state for rate limiting and deduplication
        let mut msg_state = ClientMessageState {
            auth_session: session_id,
            ..ClientMessageState::default()
        };

        // Server-side heartbeat: detect dead connections via Ping/Pong
        let mut ping_interval = tokio::time::interval(Duration::from_secs(30));
        ping_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping_interval.tick().await; // consume the immediate first tick
        let mut awaiting_pong = false;

        // Presence backstop, with per-socket jitter.
        let jitter =
            Duration::from_millis(u64::try_from(Uuid::new_v4().as_u128() % 10_000).unwrap_or(0));
        let mut presence_backstop = tokio::time::interval_at(
            tokio::time::Instant::now() + audience_mod::PRESENCE_BACKSTOP_INTERVAL + jitter,
            audience_mod::PRESENCE_BACKSTOP_INTERVAL,
        );
        let backstop_trigger = crate::ws::test_hooks::backstop_trigger(user_id);
        presence_backstop.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        // Re-check the committed session row at least every 60 s (B.4): a
        // session ended without a notice (or while pub/sub was down) closes
        // the socket here at the latest.
        let recheck_every = Duration::from_secs(state.config.session_recheck_secs.clamp(1, 60));
        let mut session_recheck =
            tokio::time::interval_at(tokio::time::Instant::now() + recheck_every, recheck_every);
        session_recheck.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        // Access: woken by every bump (cheap staleness check, then a
        // debounced revalidation), a retry after a failed revalidation, and a
        // jittered backstop that re-checks everything.
        let mut wake_rx = super::access::registry().wake_receiver();
        let wake_enabled = !crate::ws::test_hooks::access_wake_disabled(user_id);
        let mut revalidate_at: Option<tokio::time::Instant> = None;
        let mut access_backstop = tokio::time::interval_at(
            tokio::time::Instant::now() + jittered(recheck_every),
            recheck_every,
        );
        access_backstop.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Per-socket jitter on the wake debounce, so a server-wide bump does
        // not start every socket's revalidation in the same instant.
        let wake_debounce = super::access::WAKE_DEBOUNCE + random_up_to(WAKE_DEBOUNCE_JITTER);
        // When to make the client resynchronise (events were dropped while a
        // revalidation was failing; spread over a few seconds).
        let mut resync_at: Option<tokio::time::Instant> = None;

        // Long operations inside an arm stop at shutdown, so the normal
        // disconnect cleanup below still runs within the bound.
        macro_rules! or_shutdown {
            ($op:expr) => {
                match tokio::select! {
                    biased;
                    () = shutdown.cancelled() => None,
                    // Boxed: these futures are large; inlined, the socket
                    // task's frame would grow by their size.
                    value = Box::pin($op) => Some(value),
                } {
                    Some(value) => value,
                    None => {
                        exit = Some(PubsubExit::ServerShutdown);
                        break;
                    }
                }
            };
        }

        // Handle incoming messages with heartbeat
        loop {
            let access_due = match (revalidate_at, access.retry_at()) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            tokio::select! {
                () = shutdown.cancelled() => {
                    info!("Server shutting down: closing socket of user={}", user_id);
                    exit = Some(PubsubExit::ServerShutdown);
                    break;
                }

                changed = wake_rx.changed(), if wake_enabled => {
                    if changed.is_ok() && revalidate_at.is_none() {
                        // The voice scope follows the peer this socket owns
                        // now; whether anything is stale is an in-memory
                        // comparison of epochs.
                        let owned = owned_voice_peer(&state.sfu, user_id, None, &tx).await;
                        access.track_voice(owned.as_ref());
                        if access.is_stale() {
                            revalidate_at = Some(tokio::time::Instant::now() + wake_debounce);
                        }
                    }
                }

                () = access.attention() => {
                    // A revalidation failed (`access_due` now includes its
                    // retry), a scope needs one (a channel recorded
                    // unchecked, an event dropped without a decision), the
                    // voice peer lost access, or a scope recovered after
                    // dropping events.
                    if access.is_stale() && revalidate_at.is_none() {
                        revalidate_at = Some(tokio::time::Instant::now() + wake_debounce);
                    }
                    if access.take_resync() && resync_at.is_none() {
                        resync_at = Some(
                            tokio::time::Instant::now() + random_up_to(RESYNC_CLOSE_SPREAD),
                        );
                    }
                }

                () = sleep_until_opt(resync_at) => {
                    info!("Closing socket so the client resynchronises: user={}", user_id);
                    exit = Some(PubsubExit::AccessResync);
                    break;
                }

                () = sleep_until_opt(access_due) => {
                    revalidate_at = None;
                    if let Err(reason) = or_shutdown!(revalidate_socket(
                        &state,
                        user_id,
                        &access,
                        &tx,
                        false,
                    ))
                    {
                        exit = Some(reason);
                        break;
                    }
                }

                _ = access_backstop.tick() => {
                    // Backstop for anything that changed access without a
                    // bump (e.g. a direct database edit): re-check every
                    // channel, membership, the admin flag and the voice peer.
                    if let Err(reason) = or_shutdown!(revalidate_socket(
                        &state,
                        user_id,
                        &access,
                        &tx,
                        true,
                    ))
                    {
                        exit = Some(reason);
                        break;
                    }
                }

                msg = ws_receiver.next() => {
                    match msg {
                        Some(Ok(Message::Text(text))) => {
                            if let Err(e) = or_shutdown!(handle_client_message(
                                &text,
                                user_id,
                                &state,
                                &tx,
                                &access,
                                &mut msg_state,
                            ))
                            {
                                if let Some(reason) = outbound_failure(&*e) {
                                    exit = Some(reason);
                                    break;
                                }
                                warn!("Error handling message: {}", e);
                                let reply = OutboundMsg::Event(ServerEvent::Error {
                                    code: "MESSAGE_ERROR".to_string(),
                                    message: e.to_string(),
                                });
                                if let Err(err) = send_outbound(&tx, reply).await {
                                    exit = Some(err.into());
                                    break;
                                }
                            }
                        }
                        Some(Ok(Message::Ping(_data))) => {
                            // Axum handles pong automatically
                            debug!("Received ping from user={}", user_id);
                        }
                        Some(Ok(Message::Pong(_))) => {
                            // Heartbeat: keep this device live (90 s TTL).
                            // Only answers to our own pings count, so a client
                            // cannot drive Valkey writes with unsolicited pongs.
                            if awaiting_pong {
                                or_shutdown!(presence_socket_refresh(
                                    &state,
                                    user_id,
                                    socket_id,
                                    &mut announce_pending,
                                ));
                            }
                            awaiting_pong = false;
                        }
                        Some(Ok(Message::Close(_))) => {
                            info!("WebSocket closed: user={}", user_id);
                            break;
                        }
                        Some(Err(e)) => {
                            warn!("WebSocket error: {}", e);
                            break;
                        }
                        None => break,
                        _ => {}
                    }
                }

                _ = session_recheck.tick() => {
                    let sid = session_id.map(|sid| sid.to_string());
                    match or_shutdown!(check_session(&state, sid.as_deref(), user_id)) {
                        SessionCheck::Active => {}
                        SessionCheck::Revoked => {
                            exit = Some(match send_outbound(&tx, session_revoked_event()).await {
                                Ok(()) => PubsubExit::SessionRevoked,
                                Err(err) => err.into(),
                            });
                            break;
                        }
                        SessionCheck::Unavailable => {
                            exit = Some(PubsubExit::SessionCheckUnavailable);
                            break;
                        }
                    }
                }

                _ = ping_interval.tick() => {
                    // Audience work that failed (database error) is retried
                    // with the heartbeat.
                    if audience_pending
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .has_work()
                    {
                        let _ = audience_wake.try_send(());
                    }
                    if awaiting_pong || sender_handle.is_finished() {
                        info!("WebSocket ping timeout: user={}", user_id);
                        break;
                    }
                    awaiting_pong = true;
                    if let Err(err) = send_outbound(&tx, OutboundMsg::Ping).await {
                        exit = Some(err.into());
                        break;
                    }
                }

                Some(()) = audience_rx.recv() => {
                    let pending = std::mem::take(
                        &mut *audience_pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner),
                    );
                    let refreshed = if pending.full {
                        or_shutdown!(audience_mod::refresh_full(&ctx, ReloadMode::Update)).map(|_| ())
                    } else {
                        or_shutdown!(audience_mod::recheck(&ctx, pending.targets))
                    };
                    if let Err(reason) = refreshed {
                        exit = Some(reason);
                        break;
                    }
                }

                () = backstop_now(backstop_trigger.as_ref()) => {
                    if let Err(reason) = or_shutdown!(audience_mod::backstop(&ctx)) {
                        exit = Some(reason);
                        break;
                    }
                }

                _ = presence_backstop.tick() => {
                    if let Err(reason) = or_shutdown!(audience_mod::backstop(&ctx)) {
                        exit = Some(reason);
                        break;
                    }
                }

                pubsub_exit = &mut pubsub_handle => {
                    // A panicked or cancelled pub/sub task is a pipeline failure too.
                    exit = Some(pubsub_exit.unwrap_or(PubsubExit::StreamEnded));
                    break;
                }
            }
        }
    }

    if let Some(code) = exit.and_then(PubsubExit::close_code) {
        warn!(
            "Closing socket ({:?}) with {}: user={}",
            exit, code, user_id
        );
        let reason = exit.map_or(CLOSE_REASON_RESYNC, PubsubExit::close_reason);
        if let (CLOSE_REASON_RESYNC, Some(cause)) = (reason, exit) {
            crate::observability::metrics::record_ws_resync_close(cause.label());
        }
        close_and_flush(&tx, &mut sender_handle, code, reason).await;
    }

    guard.release().await;
}

/// Why a bounded outbound send failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OutboundSendError {
    /// The outbound queue stayed full for [`SLOW_CLIENT_SEND_TIMEOUT`].
    #[error("client too slow: outbound queue stayed full")]
    TimedOut,
    /// The outbound queue is closed (the socket is shutting down).
    #[error("outbound queue closed")]
    Closed,
}

impl From<OutboundSendError> for PubsubExit {
    fn from(err: OutboundSendError) -> Self {
        match err {
            OutboundSendError::TimedOut => Self::SlowClient,
            OutboundSendError::Closed => Self::ClientGone,
        }
    }
}

/// Queue a message for the socket, waiting at most [`SLOW_CLIENT_SEND_TIMEOUT`]
/// for room in the outbound queue.
///
/// Every outbound send of a socket goes through here, so a stalled client can
/// never block the socket loop (or the pub/sub forwarder) indefinitely.
pub(crate) async fn send_outbound(
    tx: &mpsc::Sender<OutboundMsg>,
    msg: OutboundMsg,
) -> Result<(), OutboundSendError> {
    send_outbound_within(tx, msg, SLOW_CLIENT_SEND_TIMEOUT).await
}

/// [`send_outbound`] with a caller-chosen bound. Used for sends to *other*
/// sockets' queues (voice fan-out), which must not hold up the caller for the
/// full slow-client timeout.
pub(crate) async fn send_outbound_within(
    tx: &mpsc::Sender<OutboundMsg>,
    msg: OutboundMsg,
    timeout: Duration,
) -> Result<(), OutboundSendError> {
    match tokio::time::timeout(timeout, tx.send(msg)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_closed)) => Err(OutboundSendError::Closed),
        Err(_elapsed) => Err(OutboundSendError::TimedOut),
    }
}

/// If a (boxed) handler error means the socket must end — a failed outbound
/// send, or access checks that kept failing for
/// `access::FAILURE_CLOSE_AFTER` — returns the matching exit reason.
fn outbound_failure(err: &(dyn std::error::Error + 'static)) -> Option<PubsubExit> {
    if let Some(e) = err.downcast_ref::<OutboundSendError>() {
        return Some(PubsubExit::from(*e));
    }
    if err.downcast_ref::<AccessCheckFailed>().is_some() {
        return Some(PubsubExit::AccessCheckFailed);
    }
    match err.downcast_ref::<crate::voice::VoiceError>() {
        Some(crate::voice::VoiceError::Outbound(e)) => Some(PubsubExit::from(*e)),
        _ => None,
    }
}

/// Queue a Close frame and give the sender task up to
/// [`CLOSE_FLUSH_TIMEOUT`] to deliver it.
async fn close_and_flush(
    tx: &mpsc::Sender<OutboundMsg>,
    sender_handle: &mut tokio::task::JoinHandle<()>,
    code: u16,
    reason: &'static str,
) {
    let flush = async {
        if tx.send(OutboundMsg::Close { code, reason }).await.is_ok() {
            let _ = sender_handle.await;
        }
    };
    let _ = tokio::time::timeout(CLOSE_FLUSH_TIMEOUT, flush).await;
}

/// Queue `Ready` as the socket's first frame and release the pub/sub
/// forwarder (`start`; events published meanwhile wait in its receiver).
async fn send_ready(
    user_id: Uuid,
    tx: &mpsc::Sender<OutboundMsg>,
    start: oneshot::Sender<()>,
) -> Result<(), OutboundSendError> {
    send_outbound(
        tx,
        OutboundMsg::Event(ServerEvent::Ready {
            user_id,
            server_time: chrono::Utc::now(),
        }),
    )
    .await?;
    let _ = start.send(());
    Ok(())
}

/// Resolves when a test asks this socket to run its presence backstop now
/// (`test_hooks::run_backstop`); never otherwise.
async fn backstop_now(trigger: Option<&Arc<tokio::sync::Notify>>) {
    match trigger {
        Some(trigger) => trigger.notified().await,
        None => std::future::pending().await,
    }
}

/// A random duration in `[0, max]`.
fn random_up_to(max: Duration) -> Duration {
    let max_ms = u64::try_from(max.as_millis()).unwrap_or(0);
    let ms = Uuid::new_v4().as_u128() % u128::from(max_ms + 1);
    Duration::from_millis(u64::try_from(ms).unwrap_or(0))
}

/// Resolves at `at`, or never.
async fn sleep_until_opt(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// `period`, shifted by a random amount of up to a sixth of it (at most
/// 10 s) in either direction, so sockets that connected together do not run
/// their backstops together.
fn jittered(period: Duration) -> Duration {
    let span = (period / 6).min(Duration::from_secs(10));
    let span_ms = u64::try_from(span.as_millis()).unwrap_or(0);
    if span_ms == 0 {
        return period;
    }
    let offset = Uuid::new_v4().as_u128() % u128::from(2 * span_ms + 1);
    period.saturating_sub(span) + Duration::from_millis(u64::try_from(offset).unwrap_or(0))
}

/// The voice peer of `user_id` that the socket with queue `own` owns: in
/// the room `channel_id`, or in any room (`None`). In memory only.
async fn owned_voice_peer(
    sfu: &crate::voice::SfuServer,
    user_id: Uuid,
    channel_id: Option<Uuid>,
    own: &mpsc::Sender<OutboundMsg>,
) -> Option<OwnedVoicePeer> {
    let rooms = match channel_id {
        Some(channel_id) => sfu.get_room(channel_id).await.into_iter().collect(),
        None => sfu.rooms_snapshot().await,
    };
    for room in rooms {
        if let Some(peer) = room.get_peer(user_id).await {
            if peer.signal_tx.same_channel(own) {
                return Some(OwnedVoicePeer {
                    channel_id: room.channel_id,
                    session_id: peer.session_id,
                    admission: peer.admission(),
                });
            }
        }
    }
    None
}

/// Write one event frame. A serialisation failure is logged and skipped.
async fn write_event(
    ws_sender: &mut futures::stream::SplitSink<WebSocket, Message>,
    event: &ServerEvent,
) -> Result<(), axum::Error> {
    match serde_json::to_string(event) {
        Ok(json) => ws_sender.send(Message::Text(json.into())).await,
        Err(e) => {
            error!("Failed to serialize event: {}", e);
            Ok(())
        }
    }
}

/// The reply to an `admin_subscribe`: nothing when admin events follow,
/// otherwise the error event the client is sent; `Err` when the socket must
/// end (its access checks have kept failing for
/// `access::FAILURE_CLOSE_AFTER`, as on its own revalidation).
///
/// The request is recorded and answered by `ws::access`; the socket's
/// revalidation is the one place that decides the admin stream: whether
/// this socket's session is elevated (an elevation belongs to one session,
/// C24), read from the committed rows. The answer depends on the user epoch,
/// this socket's earlier answers and a read the request asks for. What
/// asking can make the server read is bounded there (a refusal stands for
/// its user epoch, a cooldown, a pool of its own). The request stays
/// whatever the answer: a later elevation restores delivery, and frames
/// decide on their own reads. This writes no state of its own.
pub(crate) async fn admin_subscribe_reply(
    access: &SocketAccess,
) -> Result<Option<ServerEvent>, AccessCheckFailed> {
    let error = |code: &str, message: &str| {
        Some(ServerEvent::Error {
            code: code.to_string(),
            message: message.to_string(),
        })
    };
    Ok(match access.subscribe_admin().await {
        AdminSubscription::Allowed => None,
        AdminSubscription::Refused => error(
            "ADMIN_NOT_ELEVATED",
            "Must be an elevated admin to subscribe to admin events",
        ),
        AdminSubscription::Undecided => error(
            "SERVICE_UNAVAILABLE",
            "Admin access could not be checked yet; events follow once it is",
        ),
        AdminSubscription::Failed => return Err(AccessCheckFailed),
    })
}

/// Revalidate this socket after a bump (or, with `full`, on the backstop):
/// channels, server membership, the voice room and the admin stream in one
/// pass (`SocketAccess::refresh`). A voice peer whose access is gone is
/// removed with `voice_removed`. A failed revalidation keeps the socket open
/// (fail closed, retried with backoff) until it has failed for
/// `FAILURE_CLOSE_AFTER` (1011).
async fn revalidate_socket(
    state: &AppState,
    user_id: Uuid,
    access: &SocketAccess,
    tx: &mpsc::Sender<OutboundMsg>,
    full: bool,
) -> Result<(), PubsubExit> {
    // The voice scope follows the peer this socket owns now (before a full
    // invalidation, so that covers it too).
    let owned = owned_voice_peer(&state.sfu, user_id, None, tx).await;
    access.track_voice(owned.as_ref());
    if full {
        access.force_full();
    }
    if access.refresh().await.is_err()
        && access
            .failing_for()
            .is_some_and(|d| d >= super::access::FAILURE_CLOSE_AFTER)
    {
        return Err(PubsubExit::AccessCheckFailed);
    }
    if let Some((channel_id, voice_session)) = access.take_voice_denied() {
        crate::voice::revoke::remove_socket_peer(
            &state.sfu,
            &state.db,
            state.screen_share_limiter.as_ref(),
            user_id,
            channel_id,
            voice_session,
        )
        .await;
    }
    Ok(())
}

/// The `voice_error` event for a failed voice request.
///
/// It has a machine-readable `code` (contract C30) and a text without
/// internal details. `joining`: the channel of the `voice_join` it answers,
/// if it answers one.
#[must_use]
pub fn voice_error_event(e: &crate::voice::VoiceError, joining: Option<Uuid>) -> ServerEvent {
    ServerEvent::VoiceError {
        channel_id: joining,
        code: e.code().to_string(),
        message: e.client_message(),
    }
}

/// Handle a client message.
///
/// **Internal:** Exposed for integration tests only.
#[tracing::instrument(
    skip(state, tx, access, msg_state, text),
    fields(user_id = %user_id)
)]
pub async fn handle_client_message(
    text: &str,
    user_id: Uuid,
    state: &AppState,
    tx: &mpsc::Sender<OutboundMsg>,
    access: &Arc<SocketAccess>,
    msg_state: &mut ClientMessageState,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let event: ClientEvent = serde_json::from_str(text)?;
    crate::observability::metrics::record_ws_message(event.variant_name());

    // Per-connection flood ceiling across every message type. Most events
    // (typing, subscribe, presence/status, voice signaling) have no other
    // per-message limit, so a single spamming connection is bounded here.
    // Excess messages are dropped silently — replying with an error per dropped
    // message would turn the flood into an outbound amplifier.
    if !msg_state.flood.allow() {
        debug!("Dropping WS message from user={user_id} over per-connection flood limit");
        return Ok(());
    }

    match event {
        ClientEvent::Ping => {
            send_outbound(tx, OutboundMsg::Event(ServerEvent::Pong)).await?;
        }

        ClientEvent::Subscribe { channel_id } => {
            // A socket holds a bounded number of requested channels; refused
            // before any database work.
            if !access.has_room_for(channel_id) {
                send_outbound(tx, too_many_subscriptions()).await?;
                return Ok(());
            }
            // Verify channel exists
            let Some(channel) = db::find_channel_by_id(&state.db, channel_id).await? else {
                send_outbound(
                    tx,
                    OutboundMsg::Event(ServerEvent::Error {
                        code: "CHANNEL_NOT_FOUND".to_string(),
                        message: "Channel not found".to_string(),
                    }),
                )
                .await?;
                return Ok(());
            };

            let scope = channel
                .guild_id
                .map_or(ChannelScope::Direct, ChannelScope::Guild);

            // Check VIEW_CHANNEL at the current access epochs and record the
            // result only if they are still current; an access change in
            // between makes the check run again (`ws::access`).
            // A refusal is recorded too (the client keeps the id and will not
            // ask again): the channel comes back when access does. A check
            // that could not be made (database error, epochs kept moving) is
            // recorded undecided and revalidated by the socket.
            let mut decision = None;
            for _ in 0..SUBSCRIBE_ATTEMPTS {
                let snap = access.snapshot(scope);
                let checked =
                    crate::permissions::require_channel_access(&state.db, user_id, channel_id)
                        .await;
                crate::ws::test_hooks::subscribe_after_check(user_id).await;
                let granted = match checked {
                    Ok(_) => true,
                    Err(crate::permissions::PermissionError::DatabaseError(e)) => {
                        warn!(error = %e, "Subscribe check failed; revalidated later");
                        break;
                    }
                    Err(_) => false,
                };
                match access.commit_subscribe(channel_id, scope, snap, granted) {
                    SubscribeCommit::Recorded => {
                        decision = Some(granted);
                        break;
                    }
                    SubscribeCommit::Moved => {}
                    SubscribeCommit::Full => {
                        send_outbound(tx, too_many_subscriptions()).await?;
                        return Ok(());
                    }
                }
            }
            let Some(granted) = decision else {
                if !access.record_unchecked(channel_id, scope) {
                    send_outbound(tx, too_many_subscriptions()).await?;
                    return Ok(());
                }
                send_outbound(
                    tx,
                    OutboundMsg::Event(ServerEvent::Error {
                        code: "SERVICE_UNAVAILABLE".to_string(),
                        message:
                            "Channel access could not be checked yet; events follow once it is"
                                .to_string(),
                    }),
                )
                .await?;
                return Ok(());
            };
            if !granted {
                send_outbound(
                    tx,
                    OutboundMsg::Event(ServerEvent::Error {
                        code: "FORBIDDEN".to_string(),
                        message: "You don't have permission to view this channel".to_string(),
                    }),
                )
                .await?;
                return Ok(());
            }

            send_outbound(
                tx,
                OutboundMsg::Event(ServerEvent::Subscribed { channel_id }),
            )
            .await?;
            debug!("User {} subscribed to channel {}", user_id, channel_id);
        }

        ClientEvent::Unsubscribe { channel_id } => {
            access.unsubscribe(channel_id);
            send_outbound(
                tx,
                OutboundMsg::Event(ServerEvent::Unsubscribed { channel_id }),
            )
            .await?;
            debug!("User {} unsubscribed from channel {}", user_id, channel_id);
        }

        ClientEvent::Typing { channel_id } => {
            // Only allow typing in channels the user is subscribed to and
            // may still view.
            if !access.may_act(channel_id).await {
                return Ok(());
            }

            // Server-side throttle: max 1 typing event per second per channel
            let now = Instant::now();
            if let Some(last) = msg_state.last_typing.get(&channel_id) {
                if now.duration_since(*last) < Duration::from_secs(1) {
                    return Ok(());
                }
            }
            msg_state.last_typing.insert(channel_id, now);
            msg_state
                .last_typing
                .retain(|_, last| now.duration_since(*last) < Duration::from_secs(2));

            // Nobody types in a read-only channel (the Kaiku DM, C28). A
            // database error drops the typing hint (fail closed).
            match crate::chat::read_only::is_read_only(&state.db, channel_id).await {
                Ok(false) => {}
                Err(e) => {
                    debug!(error = %e, "Typing dropped: read-only check failed");
                    return Ok(());
                }
                Ok(true) => {
                    send_outbound(
                        tx,
                        OutboundMsg::Event(ServerEvent::Error {
                            code: "CHANNEL_READ_ONLY".to_string(),
                            message: "This conversation is read-only".to_string(),
                        }),
                    )
                    .await?;
                    return Ok(());
                }
            }

            // Broadcast typing indicator
            broadcast_to_channel(
                &state.redis,
                channel_id,
                &ServerEvent::TypingStart {
                    channel_id,
                    user_id,
                },
            )
            .await?;
        }

        ClientEvent::StopTyping { channel_id } => {
            // Only allow in channels the user is subscribed to and may still
            // view.
            if !access.may_act(channel_id).await {
                return Ok(());
            }

            // No throttle on StopTyping — throttling it causes ghost typing indicators

            // Broadcast stop typing
            broadcast_to_channel(
                &state.redis,
                channel_id,
                &ServerEvent::TypingStop {
                    channel_id,
                    user_id,
                },
            )
            .await?;
        }

        // Voice events - delegate to voice handler
        ClientEvent::VoiceJoin { .. }
        | ClientEvent::VoiceLeave { .. }
        | ClientEvent::VoicePublisherOffer { .. }
        | ClientEvent::VoiceSubscriberAnswer { .. }
        | ClientEvent::VoiceIceCandidate { .. }
        | ClientEvent::VoiceMute { .. }
        | ClientEvent::VoiceUnmute { .. }
        | ClientEvent::VoiceStats { .. }
        | ClientEvent::VoiceScreenShareStart { .. }
        | ClientEvent::VoiceScreenShareStop { .. }
        | ClientEvent::VoiceWebcamStart { .. }
        | ClientEvent::VoiceWebcamStop { .. }
        | ClientEvent::VoiceSetLayerPreference { .. } => {
            let joining = match &event {
                ClientEvent::VoiceJoin { channel_id } => Some(*channel_id),
                _ => None,
            };
            if let Err(e) = crate::voice::ws_handler::handle_voice_event_for_session(
                &state.sfu,
                &state.db,
                user_id,
                msg_state.auth_session,
                event,
                tx,
                state.screen_share_limiter.as_ref(),
            )
            .await
            {
                // A reply to this socket that could not be queued ends the
                // socket like any other failed outbound send.
                if matches!(e, crate::voice::VoiceError::Outbound(_)) {
                    return Err(Box::new(e));
                }
                warn!("Voice event error: {}", e);
                send_outbound(tx, OutboundMsg::Event(voice_error_event(&e, joining))).await?;
            }
        }

        ClientEvent::SetActivity { activity } => {
            // Validate activity data if present
            if let Some(ref act) = activity {
                act.validate()
                    .map_err(|e| format!("Invalid activity: {e}"))?;
            }

            // Rate limiting: enforce minimum interval between updates
            let now = Instant::now();
            if let Some(last_update) = msg_state.activity.last_update {
                let elapsed = now.duration_since(last_update);
                if elapsed < ACTIVITY_UPDATE_INTERVAL {
                    let remaining = ACTIVITY_UPDATE_INTERVAL.saturating_sub(elapsed);
                    return Err(format!(
                        "Rate limited: wait {} seconds before next activity update",
                        remaining.as_secs() + 1
                    )
                    .into());
                }
            }

            // Deduplication: skip update if activity is unchanged
            if activity == msg_state.activity.last_activity {
                debug!("Skipping activity update: unchanged for user={}", user_id);
                return Ok(());
            }

            // Update database
            sqlx::query("UPDATE users SET activity = $1 WHERE id = $2")
                .bind(serde_json::to_value(&activity).ok())
                .bind(user_id)
                .execute(&state.db)
                .await
                .map_err(|e| format!("Failed to update activity: {e}"))?;

            // Update state for rate limiting and deduplication
            msg_state.activity.last_update = Some(now);
            activity.clone_into(&mut msg_state.activity.last_activity);

            // Broadcast to user's presence subscribers
            let event = ServerEvent::RichPresenceUpdate { user_id, activity };
            if let Err(e) =
                crate::presence::connections::publish_rich(&state.redis, user_id, &event).await
            {
                crate::presence::connections::log_unavailable(&e);
            }
        }

        ClientEvent::SetStatus { status } => {
            let status_str = match status {
                crate::db::UserStatus::Online => "online",
                crate::db::UserStatus::Away => "away",
                crate::db::UserStatus::Busy => "busy",
                // "Appear offline" (invisible) is not available: presence is
                // `offline` only while no device is connected.
                crate::db::UserStatus::Offline => {
                    send_outbound(
                        tx,
                        OutboundMsg::Event(ServerEvent::Error {
                            code: "VALIDATION_ERROR".to_string(),
                            message: "Status must be online, away or busy".to_string(),
                        }),
                    )
                    .await?;
                    return Ok(());
                }
            };
            set_presence_status(state, user_id, status_str).await?;
            debug!("User {} set status to {}", user_id, status_str);
        }

        ClientEvent::SetCustomStatus { custom_status } => {
            // Validate if setting (not clearing)
            if let Some(ref cs) = custom_status {
                cs.validate()
                    .map_err(|e| format!("Invalid custom status: {e}"))?;
            }

            // Rate limiting
            let now = Instant::now();
            if let Some(last_update) = msg_state.custom_status.last_update {
                let elapsed = now.duration_since(last_update);
                if elapsed < ACTIVITY_UPDATE_INTERVAL {
                    let remaining = ACTIVITY_UPDATE_INTERVAL.saturating_sub(elapsed);
                    return Err(format!(
                        "Rate limited: wait {} seconds before next custom status update",
                        remaining.as_secs() + 1
                    )
                    .into());
                }
            }

            // Deduplication
            if msg_state.custom_status.last_custom_status.as_ref() == Some(&custom_status) {
                debug!(
                    "Skipping custom status update: unchanged for user={}",
                    user_id
                );
                return Ok(());
            }

            // Persist to database
            let json_value = custom_status
                .as_ref()
                .and_then(|cs| serde_json::to_value(cs).ok());
            sqlx::query("UPDATE users SET custom_status = $1 WHERE id = $2")
                .bind(&json_value)
                .bind(user_id)
                .execute(&state.db)
                .await
                .map_err(|e| format!("Failed to update custom status: {e}"))?;

            // Update rate limiting state
            msg_state.custom_status.last_update = Some(now);
            msg_state.custom_status.last_custom_status = Some(custom_status.clone());

            // Broadcast to presence subscribers
            let event = ServerEvent::CustomStatusUpdate {
                user_id,
                custom_status,
            };
            if let Err(e) =
                crate::presence::connections::publish_rich(&state.redis, user_id, &event).await
            {
                crate::presence::connections::log_unavailable(&e);
            }
            debug!("User {} updated custom status", user_id);
        }

        ClientEvent::AdminSubscribe => match admin_subscribe_reply(access).await? {
            None => debug!("Admin {} subscribed to admin events", user_id),
            Some(reply) => send_outbound(tx, OutboundMsg::Event(reply)).await?,
        },

        ClientEvent::AdminUnsubscribe => {
            access.unsubscribe_admin();
            debug!("Admin {} unsubscribed from admin events", user_id);
        }

        ClientEvent::ComponentInteraction {
            message_id,
            custom_id,
            values,
        } => {
            handle_component_interaction(state, tx, user_id, message_id, &custom_id, values)
                .await?;
        }

        ClientEvent::Authenticate { .. } => {
            // Already authenticated — ignore duplicate
        }
    }

    Ok(())
}

/// Route a component click to the bot that authored the message. Mints an
/// interaction (reusing the slash-command registry: Redis owner+context keys
/// with a short TTL) and publishes `ComponentInvoked` to the owning bot. The
/// bot replies over its gateway using the existing interaction-response path.
async fn handle_component_interaction(
    state: &AppState,
    tx: &mpsc::Sender<OutboundMsg>,
    user_id: Uuid,
    message_id: Uuid,
    custom_id: &str,
    values: Vec<String>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let send_err = |code: &'static str, msg: &'static str| {
        let ev = ServerEvent::Error {
            code: code.to_string(),
            message: msg.to_string(),
        };
        async move { send_outbound(tx, OutboundMsg::Event(ev)).await }
    };

    // Rate-limit clicks per user — each interaction does Redis writes + a
    // publish + DB reads, so spammed clicks must not flood a bot or Redis.
    if let Some(rate_limiter) = &state.rate_limiter {
        let identifier = format!("component_interaction:{user_id}");
        let category = crate::ratelimit::RateLimitCategory::WsMessage;
        let allowed = match rate_limiter.check(category, &identifier).await {
            Ok(r) => r.allowed,
            // Fail open (logged, counted) while Valkey is unavailable.
            Err(_) => rate_limiter.allow_during_outage(category),
        };
        if !allowed {
            send_err("RATE_LIMITED", "You're interacting too quickly").await?;
            return Ok(());
        }
    }

    // The message must exist and the user must be able to view its channel.
    let Some(message) = db::find_message_by_id(&state.db, message_id).await? else {
        send_err("MESSAGE_NOT_FOUND", "Message not found").await?;
        return Ok(());
    };
    if crate::permissions::require_channel_access(&state.db, user_id, message.channel_id)
        .await
        .is_err()
    {
        send_err("FORBIDDEN", "You cannot interact with this message").await?;
        return Ok(());
    }

    // The message must actually carry a component with this custom_id.
    let rows: Vec<crate::chat::components::ActionRow> = message
        .components
        .as_ref()
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    if !crate::chat::components::custom_id_present(&rows, custom_id) {
        send_err("COMPONENT_NOT_FOUND", "No such component on this message").await?;
        return Ok(());
    }

    // The owning bot is the message author; it must be a bot.
    let Some(bot_id) = message.user_id else {
        send_err("COMPONENT_NOT_FOUND", "Message has no author").await?;
        return Ok(());
    };
    let is_bot = db::find_user_by_id(&state.db, bot_id)
        .await?
        .map(|u| u.is_bot)
        .unwrap_or(false);
    if !is_bot {
        send_err("COMPONENT_NOT_FOUND", "Message is not bot-authored").await?;
        return Ok(());
    }

    // The bot must still be installed in the server and see this channel,
    // like for a slash command; otherwise it is not told (its gateway drops
    // the click as well) and the person learns why nothing happens.
    if !crate::permissions::bot_can_use_channel(
        &state.db,
        bot_id,
        message.channel_id,
        crate::permissions::GuildPermissions::empty(),
    )
    .await?
    {
        send_err(
            "BOT_NOT_ALLOWED_IN_CHANNEL",
            "This bot can't be used in this channel",
        )
        .await?;
        return Ok(());
    }

    let guild_id = db::find_channel_by_id(&state.db, message.channel_id)
        .await?
        .and_then(|c| c.guild_id);

    // Mint the interaction (owner + context) with a short TTL, then publish.
    let interaction_id = Uuid::new_v4();
    let owner_key = format!("interaction:{interaction_id}:owner");
    let context_key = format!("interaction:{interaction_id}:context");
    let context = serde_json::json!({
        "user_id": user_id,
        "channel_id": message.channel_id,
        "guild_id": guild_id,
        "message_id": message_id,
        "command_name": format!("component:{custom_id}"),
    });
    state
        .redis
        .set::<(), _, _>(
            &owner_key,
            bot_id.to_string(),
            Some(fred::types::Expiration::EX(300)),
            None,
            false,
        )
        .await?;
    state
        .redis
        .set::<(), _, _>(
            &context_key,
            context.to_string(),
            Some(fred::types::Expiration::EX(300)),
            None,
            false,
        )
        .await?;

    let event = crate::ws::bot_gateway::BotServerEvent::ComponentInvoked {
        interaction_id,
        custom_id: custom_id.to_string(),
        message_id,
        guild_id,
        channel_id: message.channel_id,
        user_id,
        values,
    };
    let payload = serde_json::to_string(&event)?;
    state
        .redis
        .publish::<(), _, _>(format!("bot:{bot_id}"), payload)
        .await?;

    Ok(())
}

/// Parameters for the Redis pub/sub handler.
pub(crate) struct HandlePubsubParams {
    tx: mpsc::Sender<OutboundMsg>,
    /// Requested and allowed channels (`ws::access`).
    access: Arc<SocketAccess>,
    blocked_users: Arc<tokio::sync::RwLock<HashSet<Uuid>>>,
    user_id: Uuid,
    /// Session of the socket's token; `None` for tokens without a `sid`.
    session_id: Option<Uuid>,
    /// Users whose `presence:{id}` channel the socket follows at connect.
    presence_peer_ids: Vec<Uuid>,
    guild_ids: Vec<Uuid>,
    /// Presence audience (authorization and delivery state).
    presence: PresenceState,
    /// Wakes the socket loop to recompute the audience (coalescing).
    audience_tx: mpsc::Sender<()>,
    /// What the woken socket loop has to recompute.
    audience_pending: Arc<std::sync::Mutex<AudiencePending>>,
}

/// Why a connection's pub/sub pipeline stopped.
///
/// Every variant except [`PubsubExit::ClientGone`] means the socket can no
/// longer see all of its events, so the socket is closed and the client
/// reconnects and catches up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PubsubExit {
    /// The subscriber connection to Valkey could not be established.
    ConnectFailed,
    /// The `channel:*` pattern subscription failed.
    SubscribeFailed,
    /// The pub/sub message stream ended.
    StreamEnded,
    /// The pub/sub receiver fell behind and messages were skipped.
    Lagged,
    /// The outbound queue to the client was full.
    SlowClient,
    /// The outbound queue was closed (the socket is already shutting down).
    ClientGone,
    /// The socket's session ended (C25); the client was told with an `error`
    /// event `SESSION_REVOKED`.
    SessionRevoked,
    /// The session denylist could not be checked after the subscriptions went
    /// live (Valkey unavailable); the client retries later.
    SessionCheckUnavailable,
    /// The account was found banned during socket setup; the client was told
    /// with an `error` event `ACCOUNT_BANNED`.
    AccountBanned,
    /// Channel access could not be re-checked for
    /// `access::FAILURE_CLOSE_AFTER` (database errors or timeouts); the
    /// client reconnects and subscribes again with fresh checks.
    AccessCheckFailed,
    /// The server is shutting down (close 1012, reconnect).
    ServerShutdown,
    /// Channel events were dropped while revalidation was failing; it has
    /// recovered, and the client reconnects and catches up (close 1011).
    AccessResync,
}

impl PubsubExit {
    /// WebSocket close code to send for this exit, or `None` if the socket is
    /// already going away.
    ///
    /// 1013 = client too slow, try again later; 1011 = server-side event
    /// pipeline failed. Both mean "reconnect and catch up".
    pub(crate) const fn close_code(self) -> Option<u16> {
        match self {
            Self::SessionRevoked | Self::AccountBanned => Some(CLOSE_POLICY_VIOLATION),
            Self::SlowClient | Self::SessionCheckUnavailable => Some(CLOSE_TRY_AGAIN_LATER),
            Self::ServerShutdown => Some(CLOSE_SERVICE_RESTART),
            Self::ClientGone => None,
            Self::ConnectFailed
            | Self::SubscribeFailed
            | Self::StreamEnded
            | Self::Lagged
            | Self::AccessCheckFailed
            | Self::AccessResync => Some(CLOSE_INTERNAL_ERROR),
        }
    }

    /// A fixed name of the cause, for metrics.
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::ConnectFailed => "connect_failed",
            Self::SubscribeFailed => "subscribe_failed",
            Self::StreamEnded => "stream_ended",
            Self::Lagged => "lagged",
            Self::SlowClient => "slow_client",
            Self::ClientGone => "client_gone",
            Self::SessionRevoked => "session_revoked",
            Self::SessionCheckUnavailable => "session_check_unavailable",
            Self::AccountBanned => "account_banned",
            Self::AccessCheckFailed => "access_check_failed",
            Self::ServerShutdown => "server_shutdown",
            Self::AccessResync => "access_resync",
        }
    }

    /// Close reason sent with [`Self::close_code`] (1011/1013: "RESYNC").
    pub(crate) const fn close_reason(self) -> &'static str {
        match self {
            Self::SessionRevoked => SESSION_REVOKED,
            Self::AccountBanned => ACCOUNT_BANNED,
            Self::ServerShutdown => CLOSE_REASON_RESTART,
            _ => CLOSE_REASON_RESYNC,
        }
    }
}

/// The `error` event sent before a socket of a banned account closes (found
/// by the setup re-check; a ban notice itself uses [`session_revoked_event`]).
fn account_banned_event() -> OutboundMsg {
    OutboundMsg::Event(ServerEvent::Error {
        code: ACCOUNT_BANNED.to_string(),
        message: REFUSE_ACCOUNT_BANNED.message.to_string(),
    })
}

/// The `error` event sent before a socket of an ended session closes.
fn session_revoked_event() -> OutboundMsg {
    OutboundMsg::Event(ServerEvent::Error {
        code: SESSION_REVOKED.to_string(),
        message: REFUSE_SESSION_REVOKED.message.to_string(),
    })
}

/// Handle Redis pub/sub messages.
///
/// `subscriber` is created and later `QUIT` by the socket (see `handle_socket`).
///
/// Fires `ready` once the `channel:*` pattern subscription and all per-user
/// subscriptions have succeeded and a PING on the same connection has confirmed
/// that Valkey executed them (any failure returns `SubscribeFailed`), then waits for `start`
/// (sent by the socket after it queued `Ready`) and forwards messages until the pipeline stops.
/// The returned [`PubsubExit`] says why.
async fn handle_pubsub(
    subscriber: Client,
    params: HandlePubsubParams,
    ready: oneshot::Sender<()>,
    start: oneshot::Receiver<()>,
) -> PubsubExit {
    // Connect the socket-owned subscriber client (`connect` spawns fred's
    // connection task; the socket `QUIT`s the client during cleanup).
    let _connect_handle = subscriber.connect();

    if let Err(e) = subscriber.wait_for_connect().await {
        error!("Subscriber connection failed: {}", e);
        return PubsubExit::ConnectFailed;
    }

    // Watch for reconnects from here on (the initial connect has already been
    // announced, so only later reconnects arrive on this receiver).
    let reconnect_rx = subscriber.reconnect_rx();

    // Subscribe to pattern for all channel events
    let pubsub_stream = subscriber.message_rx();

    // Subscribe to channel pattern
    if let Err(e) = subscriber.psubscribe("channel:*").await {
        error!("Failed to psubscribe: {}", e);
        return PubsubExit::SubscribeFailed;
    }

    // Subscribe to user's own events channel (for preferences sync, etc.)
    let user_channel = channels::user_events(params.user_id);
    // Cross-device sync depends on this channel; like every subscription below,
    // a failure ends the pipeline (no `Ready`, close 1011).
    if let Err(e) = subscriber.subscribe(&user_channel).await {
        error!("Failed to subscribe to user events channel: {}", e);
        return PubsubExit::SubscribeFailed;
    }
    debug!("Subscribed to user events channel: {}", user_channel);

    // Every other subscription is required too: `Ready` promises that the
    // socket sees all of its events, so any failure ends the pipeline. One
    // SUBSCRIBE for all of them (up to `PRESENCE_PEER_LIMIT` presence
    // channels plus the user's servers).
    let other_channels: Vec<String> = std::iter::once(channels::ADMIN_EVENTS.to_string())
        .chain(
            params
                .presence_peer_ids
                .iter()
                .map(|id| channels::user_presence(*id)),
        )
        .chain(
            params
                .guild_ids
                .iter()
                .map(|id| channels::guild_events(*id)),
        )
        .collect();
    let channel_count = other_channels.len();
    if let Err(e) = subscriber.subscribe(other_channels).await {
        error!("Failed to subscribe to {} channels: {}", channel_count, e);
        return PubsubExit::SubscribeFailed;
    }
    debug!("Subscribed to {} channels", channel_count);

    // fred resolves `subscribe`/`psubscribe` as soon as the command is queued
    // on the connection, before it is written and long before Valkey has
    // executed it (the server's acks are dropped as "unused subscription
    // responses"). Under load another connection can therefore still see the
    // channel without this subscriber. A PING on the same connection is
    // answered only after Valkey has executed every command sent before it,
    // so its reply proves that all subscriptions above are active.
    if let Err(e) = subscriber.ping::<fred::types::Value>(None).await {
        error!("Subscription barrier (PING) failed: {}", e);
        return PubsubExit::SubscribeFailed;
    }

    // Subscriptions are live: the socket may now announce `Ready`.
    let _ = ready.send(());

    forward_after_start(start, pubsub_stream, reconnect_rx, &params).await
}

/// Create the per-socket subscriber client: same connection settings and
/// reconnect policy as `redis`, but with a [`SUBSCRIBER_BROADCAST_CAPACITY`]
/// pub/sub buffer. The shared client is not modified.
fn new_subscriber_client(redis: &Client) -> Client {
    let mut perf = redis.perf_config();
    perf.broadcast_channel_capacity = SUBSCRIBER_BROADCAST_CAPACITY;
    Client::new(
        redis.client_config(),
        Some(perf),
        Some(redis.connection_config().clone()),
        redis.client_reconnect_policy(),
    )
}

/// Wait for `start` (the socket has queued `Ready`), then forward messages.
///
/// Messages published before `start` stay buffered in `rx`, so `Ready` is
/// always the socket's first frame and nothing is lost. If `start` is dropped
/// the socket closed during setup and [`PubsubExit::ClientGone`] is returned.
async fn forward_after_start(
    start: oneshot::Receiver<()>,
    rx: tokio::sync::broadcast::Receiver<fred::types::Message>,
    reconnect_rx: tokio::sync::broadcast::Receiver<fred::types::config::Server>,
    params: &HandlePubsubParams,
) -> PubsubExit {
    if start.await.is_err() {
        return PubsubExit::ClientGone;
    }
    forward_until_reconnect(rx, reconnect_rx, params).await
}

/// Run [`forward_pubsub_messages`] until it stops or the subscriber connection
/// reconnects.
///
/// A plain fred client does not restore its subscriptions after a reconnect,
/// so a reconnect ends the pipeline with [`PubsubExit::StreamEnded`].
async fn forward_until_reconnect(
    rx: tokio::sync::broadcast::Receiver<fred::types::Message>,
    mut reconnect_rx: tokio::sync::broadcast::Receiver<fred::types::config::Server>,
    params: &HandlePubsubParams,
) -> PubsubExit {
    use tokio::sync::broadcast::error::RecvError;

    let reconnected = async {
        match reconnect_rx.recv().await {
            Ok(_) | Err(RecvError::Lagged(_)) => {}
            // No reconnect notifications can arrive any more.
            Err(RecvError::Closed) => std::future::pending::<()>().await,
        }
    };

    tokio::select! {
        exit = forward_pubsub_messages(rx, params) => exit,
        () = reconnected => {
            warn!(
                "Pub/sub subscriber reconnected, subscriptions lost (user {})",
                params.user_id
            );
            PubsubExit::StreamEnded
        }
    }
}

/// The frame for an event from the user's own feed (`user:{id}`).
///
/// Most of that feed is the user's own state and is written as is. What is
/// bound to a channel or a server is decided when it is written, like that
/// channel's or server's own events:
/// - a bot's answer to the user's command (and its timeout notice) by the channel the command was
///   sent in, whether the client asked for that channel or not;
/// - a new DM by the DM itself (the forwarder has just recorded it as requested, so the first read
///   confirms the user is still in it);
/// - an event reminder by membership of its server.
fn own_feed_frame(event: ServerEvent) -> OutboundMsg {
    enum Bound {
        Channel(Uuid),
        Requested(Uuid),
        Guild(Uuid),
    }
    let bound = match &event {
        ServerEvent::CommandResponse { channel_id, .. }
        | ServerEvent::CommandResponseTimeout { channel_id, .. } => {
            Some(Bound::Channel(*channel_id))
        }
        ServerEvent::DmCreated { channel } => channel
            .get("id")
            .and_then(|id| id.as_str())
            .and_then(|id| Uuid::parse_str(id).ok())
            .map(Bound::Requested),
        ServerEvent::GuildEventReminder { guild_id, .. } => Some(Bound::Guild(*guild_id)),
        _ => None,
    };
    match bound {
        Some(Bound::Channel(channel_id)) => OutboundMsg::ChannelBound { channel_id, event },
        Some(Bound::Requested(channel_id)) => OutboundMsg::Channel { channel_id, event },
        Some(Bound::Guild(guild_id)) => OutboundMsg::Guild { guild_id, event },
        None => OutboundMsg::Event(event),
    }
}

/// The `error` event for a `subscribe` beyond the socket's limit.
fn too_many_subscriptions() -> OutboundMsg {
    OutboundMsg::Event(ServerEvent::Error {
        code: "TOO_MANY_SUBSCRIPTIONS".to_string(),
        message: "Too many channel subscriptions on this connection; unsubscribe from one first"
            .to_string(),
    })
}

/// Forward pub/sub messages to the socket's outbound queue until the pipeline
/// stops, and report why it stopped.
///
/// Never drops an event silently: a lagging receiver, or an outbound queue that
/// stays full for [`SLOW_CLIENT_SEND_TIMEOUT`], ends forwarding so the socket
/// can be closed and the client can resync.
pub(crate) async fn forward_pubsub_messages(
    mut rx: tokio::sync::broadcast::Receiver<fred::types::Message>,
    params: &HandlePubsubParams,
) -> PubsubExit {
    use tokio::sync::broadcast::error::RecvError;

    macro_rules! try_forward {
        ($event:expr) => {
            try_forward!(@msg OutboundMsg::Event($event))
        };
        (@msg $msg:expr) => {
            if let Err(err) = send_outbound(&params.tx, $msg).await {
                if err == OutboundSendError::TimedOut {
                    warn!(
                        "Closing slow WebSocket client (user {}): outbound queue full for {:?}",
                        params.user_id, SLOW_CLIENT_SEND_TIMEOUT
                    );
                }
                return err.into();
            }
        };
    }

    let user_channel = channels::user_events(params.user_id);
    loop {
        let message = match rx.recv().await {
            Ok(message) => message,
            Err(RecvError::Closed) => {
                warn!("Pub/sub stream ended (user {})", params.user_id);
                return PubsubExit::StreamEnded;
            }
            Err(RecvError::Lagged(skipped)) => {
                warn!(
                    "Pub/sub receiver lagged by {} messages (user {})",
                    skipped, params.user_id
                );
                return PubsubExit::Lagged;
            }
        };
        let channel_name = message.channel.to_string();

        // Handle channel events (channel:{uuid})
        if let Some(uuid_str) = channel_name.strip_prefix("channel:") {
            if let Ok(channel_id) = Uuid::parse_str(uuid_str) {
                // Requested and (as far as known now) allowed; the final
                // decision is taken when the frame is written.
                if params.access.may_forward(channel_id) {
                    // Parse and forward the event (with block filtering)
                    if let Some(payload) = message.value.as_str() {
                        if let Ok(event) = serde_json::from_str::<ServerEvent>(&payload) {
                            // Filter events from blocked users
                            let blocked = params.blocked_users.read().await;
                            let should_filter = match &event {
                                ServerEvent::MessageNew { message, .. } => message
                                    .get("author")
                                    .and_then(|a| a.get("id"))
                                    .and_then(|id| id.as_str())
                                    .and_then(|id| Uuid::parse_str(id).ok())
                                    .is_some_and(|author_id| blocked.contains(&author_id)),
                                ServerEvent::TypingStart { user_id: uid, .. }
                                | ServerEvent::TypingStop { user_id: uid, .. }
                                | ServerEvent::VoiceUserJoined { user_id: uid, .. }
                                | ServerEvent::VoiceUserLeft { user_id: uid, .. }
                                | ServerEvent::CallParticipantJoined { user_id: uid, .. }
                                | ServerEvent::CallParticipantLeft { user_id: uid, .. } => {
                                    blocked.contains(uid)
                                }
                                _ => false,
                            };
                            drop(blocked);

                            if !should_filter {
                                try_forward!(@msg OutboundMsg::Channel { channel_id, event });
                            }
                        }
                    }
                }
            }
        }
        // Handle user events (user:{uuid}) - for preferences sync across devices
        else if channel_name == user_channel {
            if let Some(payload) = message.value.as_str() {
                // Internal session notices are consumed here, never forwarded.
                if let Ok(notice) =
                    serde_json::from_str::<crate::auth::revocation::SessionNotice>(&payload)
                {
                    use crate::auth::revocation::SessionNotice;
                    let ends_this_socket = match notice {
                        SessionNotice::SessionRevoked { session_ids } => params
                            .session_id
                            .is_some_and(|sid| session_ids.contains(&sid)),
                        SessionNotice::AllSessionsRevoked => true,
                    };
                    if ends_this_socket {
                        if let Err(err) = send_outbound(&params.tx, session_revoked_event()).await {
                            return err.into();
                        }
                        return PubsubExit::SessionRevoked;
                    }
                    continue;
                }
                if let Ok(notice) =
                    serde_json::from_str::<crate::presence::connections::PresenceNotice>(&payload)
                {
                    use crate::presence::connections::PresenceNotice;
                    match notice {
                        PresenceNotice::PresenceFence { id } => {
                            audience_mod::on_fence(&params.presence, id);
                        }
                        PresenceNotice::PresenceAudienceChanged {
                            user_id,
                            revoking,
                            block,
                            op,
                        } => {
                            audience_mod::on_audience_notice(
                                &params.presence,
                                &params.audience_pending,
                                &params.audience_tx,
                                &params.blocked_users,
                                params.user_id,
                                audience_mod::AudienceNotice {
                                    user: user_id,
                                    revoking,
                                    block,
                                    op,
                                },
                            )
                            .await;
                        }
                    }
                    continue;
                }
                if let Ok(event) = serde_json::from_str::<ServerEvent>(&payload) {
                    // DM call events about a blocked user are not shown.
                    let from_blocked = match &event {
                        ServerEvent::CallParticipantJoined { user_id: uid, .. }
                        | ServerEvent::CallParticipantLeft { user_id: uid, .. }
                        | ServerEvent::CallDeclined { user_id: uid, .. }
                        | ServerEvent::IncomingCall { initiator: uid, .. } => {
                            params.blocked_users.read().await.contains(uid)
                        }
                        _ => false,
                    };
                    if from_blocked {
                        continue;
                    }
                    // Handle block events to update the in-memory set. An
                    // unblock changes nothing here: the other side may have
                    // a block of its own, so the audience notice that comes
                    // with it re-checks the pair in the database first.
                    match &event {
                        ServerEvent::UserBlocked {
                            user_id: blocked_id,
                        } => {
                            params.blocked_users.write().await.insert(*blocked_id);
                            audience_mod::set_blocked(&params.presence, *blocked_id).await;
                        }
                        // Subscribe before forwarding: Redis keeps publish
                        // order on this connection, so the DM's first
                        // `channel:{id}` events are not filtered out.
                        ServerEvent::DmCreated { channel } => {
                            let channel_id = channel
                                .get("id")
                                .and_then(|id| id.as_str())
                                .and_then(|id| Uuid::parse_str(id).ok());
                            if let Some(channel_id) = channel_id {
                                if !params.access.insert_direct(channel_id) {
                                    // The socket cannot follow one more DM:
                                    // rather than announce a conversation
                                    // whose messages it would then filter, it
                                    // closes so the client resynchronises
                                    // (and subscribes to what it shows).
                                    warn!(
                                        "Closing socket: new DM beyond the subscription limit (user {})",
                                        params.user_id
                                    );
                                    return PubsubExit::AccessResync;
                                }
                            } else {
                                // Nothing to admit it by.
                                warn!(
                                    "DmCreated without a valid channel id dropped (user {})",
                                    params.user_id
                                );
                                continue;
                            }
                        }
                        _ => {}
                    }

                    try_forward!(@msg own_feed_frame(event));
                }
            }
        }
        // Handle admin events
        else if channel_name == channels::ADMIN_EVENTS {
            // Only while the socket is subscribed to the admin stream; the
            // decision is taken when the frame is written, like a channel
            // event's.
            if params.access.may_forward_admin() {
                if let Some(payload) = message.value.as_str() {
                    if let Ok(event) = serde_json::from_str::<ServerEvent>(&payload) {
                        try_forward!(@msg OutboundMsg::Admin(event));
                    }
                }
            }
        }
        // Handle presence events (presence:{uuid}): only from current
        // presence peers that are not blocked either way. Status updates
        // arrive versioned and are dropped unless newer than what this socket
        // already sent for that peer (snapshot or live).
        else if let Some(uid) = channel_name
            .strip_prefix("presence:")
            .and_then(|id| Uuid::parse_str(id).ok())
        {
            let Some(payload) = message.value.as_str() else {
                continue;
            };
            if let Err(err) =
                audience_mod::forward_presence(&params.presence, &params.tx, uid, &payload).await
            {
                return err.into();
            }
        }
        // Handle user events (user:{uuid}) for cross-device sync
        else if channel_name.starts_with("user:") {
            // Forward all user-targeted events (read sync, etc.)
            if let Some(payload) = message.value.as_str() {
                if let Ok(event) = serde_json::from_str::<ServerEvent>(&payload) {
                    try_forward!(@msg own_feed_frame(event));
                }
            }
        }
        // Handle guild events (guild:{uuid}) for state sync
        else if let Some(guild_id) = channel_name
            .strip_prefix("guild:")
            .and_then(|id| Uuid::parse_str(id).ok())
        {
            // Forward guild/member patch events to the server's members;
            // membership is decided when the frame is written.
            if let Some(payload) = message.value.as_str() {
                if let Ok(crate::presence::connections::PresenceNotice::PresenceAudienceChanged {
                    user_id,
                    revoking,
                    block,
                    op,
                }) = serde_json::from_str(&payload)
                {
                    audience_mod::on_audience_notice(
                        &params.presence,
                        &params.audience_pending,
                        &params.audience_tx,
                        &params.blocked_users,
                        params.user_id,
                        audience_mod::AudienceNotice {
                            user: user_id,
                            revoking,
                            block,
                            op,
                        },
                    )
                    .await;
                    continue;
                }
                if let Ok(event) = serde_json::from_str::<ServerEvent>(&payload) {
                    try_forward!(@msg OutboundMsg::Guild { guild_id, event });
                }
            }
        }
    }
}

/// Spawn a background task that periodically clears expired custom statuses.
///
/// Runs every 60 seconds. For each expired status:
/// 1. Clears `custom_status` to NULL in the database
/// 2. Broadcasts `CustomStatusUpdate { custom_status: None }` to friends
pub fn spawn_custom_status_sweep(
    db: sqlx::PgPool,
    redis: fred::clients::Client,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(keep_running("custom_status_sweep", async move || {
        let mut interval = tokio::time::interval(std::time::Duration::from_mins(1));
        loop {
            interval.tick().await;

            // Find expired custom statuses
            let expired: Vec<(Uuid,)> = match sqlx::query_as(
                r"
                SELECT id FROM users
                WHERE custom_status IS NOT NULL
                  AND custom_status->>'expires_at' IS NOT NULL
                  AND (custom_status->>'expires_at')::timestamptz <= NOW()
                ",
            )
            .fetch_all(&db)
            .await
            {
                Ok(rows) => rows,
                Err(e) => {
                    warn!(error = %e, "Custom status sweep: query failed");
                    continue;
                }
            };

            if expired.is_empty() {
                continue;
            }

            let user_ids: Vec<Uuid> = expired.into_iter().map(|(id,)| id).collect();
            debug!(count = user_ids.len(), "Clearing expired custom statuses");

            // Clear in database, repeating the expiry condition: a custom
            // status set again since the query above is kept.
            let user_ids: Vec<Uuid> = match sqlx::query_as::<_, (Uuid,)>(
                r"
                UPDATE users SET custom_status = NULL
                WHERE id = ANY($1)
                  AND custom_status IS NOT NULL
                  AND custom_status->>'expires_at' IS NOT NULL
                  AND (custom_status->>'expires_at')::timestamptz <= NOW()
                RETURNING id
                ",
            )
            .bind(&user_ids)
            .fetch_all(&db)
            .await
            {
                Ok(rows) => rows.into_iter().map(|(id,)| id).collect(),
                Err(e) => {
                    warn!(error = %e, "Custom status sweep: clear failed");
                    continue;
                }
            };

            // Broadcast to friends
            for uid in &user_ids {
                let event = ServerEvent::CustomStatusUpdate {
                    user_id: *uid,
                    custom_status: None,
                };
                if let Err(e) =
                    crate::presence::connections::publish_rich(&redis, *uid, &event).await
                {
                    crate::presence::connections::log_unavailable(&e);
                }
            }
        }
    }))
}

/// Store the status the user chose (`online`, `away`, `busy`). Bumps
/// `presence_seq` and marks the change dirty (unpublished) until it is
/// reconciled; returns the stored status and the new sequence.
async fn set_chosen_status(
    state: &AppState,
    user_id: Uuid,
    status: &str,
) -> Result<(String, i64), sqlx::Error> {
    sqlx::query_as(
        r"
        UPDATE users u
        SET status = $1::user_status, presence_seq = u.presence_seq + 1,
            presence_dirty_since = COALESCE(u.presence_dirty_since, NOW())
        WHERE u.id = $2
        RETURNING u.status::text, u.presence_seq
        ",
    )
    .bind(status)
    .bind(user_id)
    .fetch_one(&state.db)
    .await
}

/// `set_status`: store the chosen status and reconcile what observers see in
/// one atomic Valkey step
/// ([`connections::reconcile`](crate::presence::connections::reconcile)). A
/// change that a newer one already overtook (another device) publishes
/// nothing.
///
/// If Valkey cannot be reached the change stays marked dirty in the database
/// and the presence sweeper (any server) reconciles it, even if this socket
/// closes.
async fn set_presence_status(
    state: &AppState,
    user_id: Uuid,
    status: &str,
) -> Result<(), sqlx::Error> {
    use crate::presence::connections;

    let (stored, seq) = set_chosen_status(state, user_id, status).await?;
    let shown = connections::effective_status(&stored, Some(true));
    match connections::reconcile(&state.redis, user_id, seq, shown, connections::now_ms()).await {
        // `Ahead`: a newer status change reconciles itself (and clears the
        // mark then).
        Ok(_) => connections::clear_dirty(&state.db, user_id, seq).await,
        Err(e) => connections::log_unavailable(&e),
    }
    Ok(())
}

/// Bring what observers see in line with the database (late announcement,
/// recovery, stale registration); see
/// [`connections::reconcile_from_db`](crate::presence::connections::reconcile_from_db).
/// An error means "still owed": the caller retries on the next heartbeat.
async fn reconcile_presence(
    state: &AppState,
    user_id: Uuid,
) -> Result<(), crate::presence::connections::ReconcileOwed> {
    crate::presence::connections::reconcile_from_db(&state.db, &state.redis, user_id).await
}

/// A fully set up socket becomes one of the user's live devices.
///
/// Sets the stored status to `online` only when it is `offline` (a chosen
/// `away`/`busy` survives a reconnect), then registers the socket. The first
/// live device shows the user's status in the same atomic Valkey step, unless
/// a newer status change has been applied since the read.
///
/// If this socket was the first live device but could not show the status
/// (status lookup failed, or the read was stale), it reconciles from a fresh
/// read. Returns `true` when that is still owed; the socket retries on its
/// next heartbeat ([`presence_socket_refresh`]). Valkey errors are logged and
/// the socket carries on; the next heartbeat registers it.
async fn presence_socket_up(state: &AppState, user_id: Uuid, socket_id: Uuid) -> bool {
    use crate::presence::connections;

    let stored = match mark_connected(&state.db, user_id).await {
        Ok(stored) => Some(stored),
        Err(e) => {
            warn!("Failed to update presence on connect: {}", e);
            None
        }
    };
    let status = stored
        .as_ref()
        .map(|(s, seq)| (connections::effective_status(s, Some(true)), *seq));
    let outcome = match connections::socket_online_detailed(
        &state.redis,
        user_id,
        socket_id,
        connections::now_ms(),
        status,
    )
    .await
    {
        Ok(outcome) => outcome,
        Err(e) => {
            connections::log_unavailable(&e);
            return false;
        }
    };
    if outcome.stale || (outcome.first && stored.is_none()) {
        return reconcile_presence(state, user_id).await.is_err();
    }
    false
}

/// Heartbeat: extend this socket's expiry. If the socket had dropped out of
/// the set (e.g. Valkey was unreachable for longer than the TTL) and it is the
/// user's only live device again, or a reconcile is still owed
/// (`announce_pending`: failed status lookup at connect, failed `set_status`
/// publish), reconcile from the database. Publishes only what differs from
/// what observers last saw.
async fn presence_socket_refresh(
    state: &AppState,
    user_id: Uuid,
    socket_id: Uuid,
    announce_pending: &mut bool,
) {
    use crate::presence::connections;

    match connections::socket_online(&state.redis, user_id, socket_id, connections::now_ms()).await
    {
        Ok(first) => *announce_pending |= first,
        Err(e) => connections::log_unavailable(&e),
    }
    if *announce_pending && reconcile_presence(state, user_id).await.is_ok() {
        *announce_pending = false;
    }
}

/// The socket closes: remove it from the user's devices. The last live device
/// announces `offline` in the same atomic Valkey step and resets a stored
/// `online` to `offline` (a chosen `away`/`busy` is kept). If the Valkey command fails, the
/// socket's entry expires and the presence sweeper announces `offline` and resets the status
/// instead.
async fn presence_socket_down(state: &AppState, user_id: Uuid, socket_id: Uuid) {
    use crate::presence::connections;

    let last = match connections::socket_offline_announce(
        &state.redis,
        user_id,
        socket_id,
        connections::now_ms(),
    )
    .await
    {
        Ok(last) => last,
        Err(e) => {
            connections::log_unavailable(&e);
            false
        }
    };
    if last {
        if let Err(e) = sqlx::query(
            "UPDATE users SET status = 'offline'::user_status WHERE id = $1 AND status = 'online'",
        )
        .bind(user_id)
        .execute(&state.db)
        .await
        {
            warn!("Failed to update presence on disconnect: {}", e);
        }
    }
}

/// Connect: stored `offline` becomes `online`. Returns the
/// stored presence afterwards (see `stored_presence_sql!`).
async fn mark_connected(db: &sqlx::PgPool, user_id: Uuid) -> Result<(String, i64), sqlx::Error> {
    sqlx::query_as(concat!(
        r"
        UPDATE users u
        SET status = CASE
            WHEN u.status = 'offline' THEN 'online'::user_status
            ELSE u.status
        END
        WHERE u.id = $1
        RETURNING ",
        stored_presence_sql!(),
        ", u.presence_seq"
    ))
    .bind(user_id)
    .fetch_one(db)
    .await
}

#[cfg(test)]
mod pubsub_tests {
    use fred::types::config::Server;
    use fred::types::{Message as PubsubMessage, MessageKind, Value as PubsubValue};

    use super::*;

    const CHANNEL: Uuid = Uuid::from_u128(0x0192_0000_0000_7000_8000_0000_0000_0001);
    const OWN_SESSION: Uuid = Uuid::from_u128(0x0192_0000_0000_7000_8000_0000_0000_0051);
    const OTHER_SESSION: Uuid = Uuid::from_u128(0x0192_0000_0000_7000_8000_0000_0000_0052);

    fn session_notice(user_id: Uuid, session_ids: Vec<Uuid>) -> PubsubMessage {
        let notice = crate::auth::revocation::SessionNotice::SessionRevoked { session_ids };
        PubsubMessage {
            channel: channels::user_events(user_id).into(),
            value: PubsubValue::from(serde_json::to_string(&notice).expect("serialize")),
            kind: MessageKind::Message,
            server: Server::new("127.0.0.1", 6379),
        }
    }

    #[test]
    fn session_notice_wire_format() {
        let notice = crate::auth::revocation::SessionNotice::SessionRevoked {
            session_ids: vec![OWN_SESSION],
        };
        assert_eq!(
            serde_json::to_value(&notice).unwrap(),
            serde_json::json!({ "type": "session_revoked", "session_ids": [OWN_SESSION] })
        );
    }

    #[tokio::test]
    async fn own_session_revoked_sends_error_and_ends_pipeline() {
        let (btx, brx) = tokio::sync::broadcast::channel(8);
        let (params, mut rx) = test_params(16);
        btx.send(session_notice(
            params.user_id,
            vec![OTHER_SESSION, OWN_SESSION],
        ))
        .unwrap();

        assert_eq!(
            forward_pubsub_messages(brx, &params).await,
            PubsubExit::SessionRevoked
        );
        match rx.recv().await {
            Some(OutboundMsg::Event(ServerEvent::Error { code, .. })) => {
                assert_eq!(code, "SESSION_REVOKED");
            }
            other => panic!("expected SESSION_REVOKED error, got {other:?}"),
        }
        assert_eq!(PubsubExit::SessionRevoked.close_code(), Some(1008));
        assert_eq!(PubsubExit::SessionRevoked.close_reason(), "SESSION_REVOKED");
    }

    #[tokio::test]
    async fn all_sessions_revoked_ends_every_socket() {
        let (btx, brx) = tokio::sync::broadcast::channel(8);
        let (mut params, mut rx) = test_params(16);
        // Also a socket whose token carried no session id.
        params.session_id = None;
        let notice = crate::auth::revocation::SessionNotice::AllSessionsRevoked;
        btx.send(PubsubMessage {
            channel: channels::user_events(params.user_id).into(),
            value: PubsubValue::from(serde_json::to_string(&notice).expect("serialize")),
            kind: MessageKind::Message,
            server: Server::new("127.0.0.1", 6379),
        })
        .unwrap();

        assert_eq!(
            forward_pubsub_messages(brx, &params).await,
            PubsubExit::SessionRevoked
        );
        match rx.recv().await {
            Some(OutboundMsg::Event(ServerEvent::Error { code, .. })) => {
                assert_eq!(code, "SESSION_REVOKED");
            }
            other => panic!("expected SESSION_REVOKED error, got {other:?}"),
        }
        assert_eq!(
            serde_json::to_value(&notice).unwrap(),
            serde_json::json!({ "type": "all_sessions_revoked" })
        );
    }

    #[tokio::test]
    async fn other_session_revoked_is_consumed_not_forwarded() {
        let (btx, brx) = tokio::sync::broadcast::channel(8);
        let (params, mut rx) = test_params(16);
        btx.send(session_notice(params.user_id, vec![OTHER_SESSION]))
            .unwrap();
        btx.send(channel_message(CHANNEL, &typing_event())).unwrap();
        params.access.insert_direct(CHANNEL);
        drop(btx);

        assert_eq!(
            forward_pubsub_messages(brx, &params).await,
            PubsubExit::StreamEnded
        );
        // Only the channel event reaches the client.
        assert!(matches!(
            rx.recv().await,
            Some(OutboundMsg::Channel {
                event: ServerEvent::TypingStart { .. },
                ..
            })
        ));
        assert!(rx.try_recv().is_err());
    }

    fn test_params(capacity: usize) -> (HandlePubsubParams, mpsc::Receiver<OutboundMsg>) {
        let (tx, rx) = mpsc::channel(capacity);
        let params = HandlePubsubParams {
            tx,
            access: SocketAccess::new(
                Uuid::from_u128(0x0192_0000_0000_7000_8000_0000_0000_00aa),
                // Never connected: these tests cause no revalidation.
                sqlx::PgPool::connect_lazy("postgres://localhost/unused").expect("lazy pool"),
            ),
            blocked_users: Arc::new(tokio::sync::RwLock::new(HashSet::new())),
            user_id: Uuid::from_u128(0x0192_0000_0000_7000_8000_0000_0000_00aa),
            session_id: Some(OWN_SESSION),
            presence_peer_ids: Vec::new(),
            guild_ids: Vec::new(),
            presence: PresenceState::new(Audience::default(), &[]),
            audience_tx: mpsc::channel(1).0,
            audience_pending: Arc::default(),
        };
        (params, rx)
    }

    fn typing_event() -> ServerEvent {
        ServerEvent::TypingStart {
            channel_id: CHANNEL,
            user_id: Uuid::from_u128(0x0192_0000_0000_7000_8000_0000_0000_00bb),
        }
    }

    fn channel_message(channel_id: Uuid, event: &ServerEvent) -> PubsubMessage {
        PubsubMessage {
            channel: channels::channel_events(channel_id).into(),
            value: PubsubValue::from(serde_json::to_string(event).expect("serialize event")),
            kind: MessageKind::PMessage,
            server: Server::new("127.0.0.1", 6379),
        }
    }

    /// A new DM that the socket cannot follow any more (it holds as many DMs
    /// as it may) is not announced with its messages then filtered: the
    /// pipeline ends so the socket closes with a resynchronising 1011. Server
    /// channels do not count against DMs.
    #[tokio::test]
    async fn a_dm_beyond_the_limit_ends_the_socket_for_a_resync() {
        use super::super::access::{
            ChannelScope, SubscribeCommit, MAX_REQUESTED_CHANNELS, MAX_REQUESTED_DIRECT,
        };
        let dm_created = |id: Uuid| PubsubMessage {
            channel: channels::user_events(Uuid::from_u128(
                0x0192_0000_0000_7000_8000_0000_0000_00aa,
            ))
            .into(),
            value: PubsubValue::from(
                serde_json::to_string(&ServerEvent::DmCreated {
                    channel: serde_json::json!({ "id": id }),
                })
                .expect("serialize"),
            ),
            kind: MessageKind::Message,
            server: Server::new("127.0.0.1", 6379),
        };

        // Full of server channels: a new DM still fits.
        let (params, mut rx) = test_params(16);
        let scope = ChannelScope::Guild(Uuid::new_v4());
        for _ in 0..MAX_REQUESTED_CHANNELS {
            let snap = params.access.snapshot(scope);
            assert_eq!(
                params
                    .access
                    .commit_subscribe(Uuid::new_v4(), scope, snap, true),
                SubscribeCommit::Recorded
            );
        }
        let (btx, brx) = tokio::sync::broadcast::channel(8);
        btx.send(dm_created(CHANNEL)).unwrap();
        drop(btx);
        assert!(matches!(
            forward_pubsub_messages(brx, &params).await,
            PubsubExit::StreamEnded
        ));
        assert!(params.access.is_requested(CHANNEL));
        assert!(matches!(
            rx.recv().await,
            Some(OutboundMsg::Channel {
                event: ServerEvent::DmCreated { .. },
                ..
            })
        ));

        // Full of DMs as well: the next one ends the pipeline, unannounced.
        for _ in 1..MAX_REQUESTED_DIRECT {
            assert!(params.access.insert_direct(Uuid::new_v4()));
        }
        let one_more = Uuid::new_v4();
        let (btx, brx) = tokio::sync::broadcast::channel(8);
        btx.send(dm_created(one_more)).unwrap();
        drop(btx);
        let exit = forward_pubsub_messages(brx, &params).await;
        assert_eq!(exit, PubsubExit::AccessResync);
        assert_eq!(
            (exit.close_code(), exit.close_reason()),
            (Some(1011), "RESYNC")
        );
        assert!(!params.access.is_requested(one_more));
        assert!(rx.try_recv().is_err(), "the DM was announced all the same");
    }

    #[tokio::test]
    async fn dm_created_subscribes_before_forwarding() {
        let (btx, brx) = tokio::sync::broadcast::channel(8);
        let (params, mut rx) = test_params(16);
        let dm_created = ServerEvent::DmCreated {
            channel: serde_json::json!({ "id": CHANNEL }),
        };
        btx.send(PubsubMessage {
            channel: channels::user_events(params.user_id).into(),
            value: PubsubValue::from(serde_json::to_string(&dm_created).expect("serialize")),
            kind: MessageKind::Message,
            server: Server::new("127.0.0.1", 6379),
        })
        .unwrap();
        btx.send(channel_message(CHANNEL, &typing_event())).unwrap();
        drop(btx);

        assert!(matches!(
            forward_pubsub_messages(brx, &params).await,
            PubsubExit::StreamEnded
        ));
        // Requested at once; allowed after a revalidation confirms it.
        assert!(params.access.is_requested(CHANNEL));
        assert!(matches!(
            rx.recv().await,
            Some(OutboundMsg::Channel {
                event: ServerEvent::DmCreated { .. },
                ..
            })
        ));
        assert!(matches!(
            rx.recv().await,
            Some(OutboundMsg::Channel {
                event: ServerEvent::TypingStart { .. },
                ..
            })
        ));
    }

    const PEER: Uuid = Uuid::from_u128(0x0192_0000_0000_7000_8000_0000_0000_00cc);

    /// A raw message on `channel` (as published).
    fn raw_message(channel: String, payload: String) -> PubsubMessage {
        PubsubMessage {
            channel: channel.into(),
            value: PubsubValue::from(payload),
            kind: MessageKind::Message,
            server: Server::new("127.0.0.1", 6379),
        }
    }

    /// A versioned status update of `PEER`, as the presence scripts publish it.
    fn versioned_status(v: u64, status: &str) -> PubsubMessage {
        let event = crate::presence::connections::status_event_json(PEER, status);
        raw_message(
            channels::user_presence(PEER),
            format!(r#"{{"v":{v},"event":{event}}}"#),
        )
    }

    /// Forward `messages` and return the statuses the socket received.
    async fn forwarded_statuses(
        params: &HandlePubsubParams,
        rx: &mut mpsc::Receiver<OutboundMsg>,
        messages: Vec<PubsubMessage>,
    ) -> Vec<String> {
        let (btx, brx) = tokio::sync::broadcast::channel(16);
        for message in messages {
            btx.send(message).unwrap();
        }
        drop(btx);
        assert!(matches!(
            forward_pubsub_messages(brx, params).await,
            PubsubExit::StreamEnded
        ));
        let mut statuses = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            if let OutboundMsg::Event(ServerEvent::PresenceUpdate { status, .. }) = msg {
                statuses.push(status);
            }
        }
        statuses
    }

    #[tokio::test]
    async fn presence_updates_older_than_sent_version_are_dropped() {
        let (params, mut rx) = test_params(16);
        {
            let mut audience = params.presence.audience.lock().await;
            audience.peers.insert(PEER);
            // The connect snapshot already sent version 2 of this peer.
            audience.versions.insert(PEER, 2);
        }

        let statuses = forwarded_statuses(
            &params,
            &mut rx,
            vec![
                versioned_status(1, "online"),
                versioned_status(2, "online"),
                versioned_status(4, "busy"),
                versioned_status(3, "offline"),
                versioned_status(5, "offline"),
            ],
        )
        .await;

        assert_eq!(statuses, ["busy", "offline"]);
        assert_eq!(
            params.presence.audience.lock().await.versions.get(&PEER),
            Some(&5)
        );
    }

    #[tokio::test]
    async fn presence_of_non_peers_and_blocked_users_is_dropped() {
        let (params, mut rx) = test_params(16);
        // Not a peer: nothing forwarded.
        let statuses =
            forwarded_statuses(&params, &mut rx, vec![versioned_status(1, "online")]).await;
        assert!(statuses.is_empty());

        // A peer, but blocked.
        {
            let mut audience = params.presence.audience.lock().await;
            audience.peers.insert(PEER);
            audience.blocked.insert(PEER);
        }
        let statuses =
            forwarded_statuses(&params, &mut rx, vec![versioned_status(2, "online")]).await;
        assert!(statuses.is_empty());
    }

    #[tokio::test]
    async fn audience_notice_is_consumed_and_wakes_the_socket() {
        use crate::presence::connections::PresenceNotice;

        let (mut params, mut rx) = test_params(16);
        let (audience_tx, mut audience_rx) = mpsc::channel(1);
        params.audience_tx = audience_tx;
        let notice = |user_id| {
            serde_json::to_string(&PresenceNotice::PresenceAudienceChanged {
                user_id,
                revoking: false,
                block: false,
                op: None,
            })
            .unwrap()
        };
        let guild = Uuid::from_u128(0x0192_0000_0000_7000_8000_0000_0000_00dd);

        // Another member (a current peer) left: suspended at once, so its
        // next update in the same stream is not forwarded; re-check it.
        params.presence.audience.lock().await.peers.insert(PEER);
        let statuses = forwarded_statuses(
            &params,
            &mut rx,
            vec![
                raw_message(channels::guild_events(guild), notice(Some(PEER))),
                versioned_status(1, "busy"),
            ],
        )
        .await;
        assert!(statuses.is_empty(), "suspended before the next message");
        assert!(params
            .presence
            .audience
            .lock()
            .await
            .suspended
            .contains(&PEER));
        assert!(rx.try_recv().is_err(), "notice must not be forwarded");
        assert_eq!(audience_rx.try_recv(), Ok(()));
        {
            let pending = params.audience_pending.lock().unwrap();
            assert!(!pending.full);
            assert!(pending.targets.contains(&PEER));
        }

        // Own change (user channel, or a server notice naming this user):
        // full reload.
        let own = params.user_id;
        forwarded_statuses(
            &params,
            &mut rx,
            vec![
                raw_message(channels::user_events(own), notice(None)),
                raw_message(channels::guild_events(guild), notice(Some(own))),
            ],
        )
        .await;
        assert!(rx.try_recv().is_err(), "notice must not be forwarded");
        assert_eq!(audience_rx.try_recv(), Ok(()));
        assert!(params.audience_pending.lock().unwrap().full);

        // A pre-commit (revoking) block notice: suspended and treated as
        // blocked for channel events at once; nothing queued until the
        // post-commit notice.
        let other = Uuid::from_u128(0x0192_0000_0000_7000_8000_0000_0000_00ee);
        params.presence.audience.lock().await.peers.insert(other);
        let revoking = serde_json::to_string(&PresenceNotice::PresenceAudienceChanged {
            user_id: Some(other),
            revoking: true,
            block: true,
            op: Some(Uuid::from_u128(0xff)),
        })
        .unwrap();
        forwarded_statuses(
            &params,
            &mut rx,
            vec![raw_message(channels::user_events(own), revoking)],
        )
        .await;
        assert!(audience_rx.try_recv().is_err(), "nothing to re-check yet");
        assert!(!params.presence.audience.lock().await.allowed(&other));
        assert!(params.blocked_users.read().await.contains(&other));
    }

    #[tokio::test]
    async fn forward_returns_stream_ended_when_sender_dropped() {
        let (btx, brx) = tokio::sync::broadcast::channel::<PubsubMessage>(8);
        let (params, _rx) = test_params(16);
        drop(btx);
        assert!(matches!(
            forward_pubsub_messages(brx, &params).await,
            PubsubExit::StreamEnded
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn forward_returns_slow_client_when_send_times_out() {
        let (btx, brx) = tokio::sync::broadcast::channel(8);
        let (params, _rx_never_drained) = test_params(1); // outbound capacity 1
        params.access.insert_direct(CHANNEL);
        for _ in 0..2 {
            btx.send(channel_message(CHANNEL, &typing_event())).unwrap();
        }
        let started = tokio::time::Instant::now();
        assert!(matches!(
            forward_pubsub_messages(brx, &params).await,
            PubsubExit::SlowClient
        ));
        assert!(started.elapsed() >= SLOW_CLIENT_SEND_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn forward_waits_for_briefly_full_queue_instead_of_closing() {
        // A burst (e.g. the presence snapshot) can fill the queue; as long as
        // the client drains it within the timeout, nothing is dropped and the
        // socket stays open.
        let (btx, brx) = tokio::sync::broadcast::channel(8);
        let (params, mut rx) = test_params(1);
        params.access.insert_direct(CHANNEL);
        for _ in 0..3 {
            btx.send(channel_message(CHANNEL, &typing_event())).unwrap();
        }
        let forward = forward_pubsub_messages(brx, &params);
        tokio::pin!(forward);
        let drain = async {
            for _ in 0..3 {
                tokio::time::sleep(SLOW_CLIENT_SEND_TIMEOUT / 2).await;
                assert!(matches!(
                    rx.recv().await,
                    Some(OutboundMsg::Channel {
                        event: ServerEvent::TypingStart { .. },
                        ..
                    })
                ));
            }
        };
        tokio::select! {
            exit = &mut forward => panic!("forwarding stopped early: {exit:?}"),
            () = drain => {}
        }
    }

    #[tokio::test]
    async fn forward_returns_lagged_when_broadcast_overflows() {
        let (btx, brx) = tokio::sync::broadcast::channel(1);
        let (params, _rx) = test_params(16);
        params.access.insert_direct(CHANNEL);
        for _ in 0..3 {
            btx.send(channel_message(CHANNEL, &typing_event())).unwrap();
        }
        assert!(matches!(
            forward_pubsub_messages(brx, &params).await,
            PubsubExit::Lagged
        ));
    }

    #[tokio::test]
    async fn forward_returns_client_gone_when_outbound_closed() {
        let (btx, brx) = tokio::sync::broadcast::channel(8);
        let (params, rx) = test_params(16);
        params.access.insert_direct(CHANNEL);
        drop(rx);
        btx.send(channel_message(CHANNEL, &typing_event())).unwrap();
        assert!(matches!(
            forward_pubsub_messages(brx, &params).await,
            PubsubExit::ClientGone
        ));
    }

    #[tokio::test]
    async fn forward_returns_stream_ended_on_subscriber_reconnect() {
        // A plain fred client does not restore subscriptions after a reconnect,
        // so a reconnect must end forwarding instead of leaving a silent socket.
        let (_btx, brx) = tokio::sync::broadcast::channel::<PubsubMessage>(8);
        let (reconnect_tx, reconnect_rx) = tokio::sync::broadcast::channel::<Server>(1);
        let (params, _rx) = test_params(16);
        reconnect_tx.send(Server::new("127.0.0.1", 6379)).unwrap();
        let exit = tokio::time::timeout(
            Duration::from_secs(1),
            forward_until_reconnect(brx, reconnect_rx, &params),
        )
        .await
        .expect("forwarding must stop on reconnect");
        assert!(matches!(exit, PubsubExit::StreamEnded));
    }

    #[tokio::test]
    async fn forward_keeps_running_without_reconnect() {
        let (btx, brx) = tokio::sync::broadcast::channel::<PubsubMessage>(8);
        let (_reconnect_tx, reconnect_rx) = tokio::sync::broadcast::channel::<Server>(1);
        let (params, mut rx) = test_params(16);
        params.access.insert_direct(CHANNEL);
        btx.send(channel_message(CHANNEL, &typing_event())).unwrap();
        let forward = forward_until_reconnect(brx, reconnect_rx, &params);
        tokio::pin!(forward);
        tokio::select! {
            _ = &mut forward => panic!("forwarding stopped without a reason"),
            msg = rx.recv() => assert!(matches!(
                msg,
                Some(OutboundMsg::Channel {
                event: ServerEvent::TypingStart { .. },
                ..
            })
            )),
        }
    }

    #[tokio::test]
    async fn forwarding_waits_for_start_so_ready_is_first() {
        let (btx, brx) = tokio::sync::broadcast::channel::<PubsubMessage>(8);
        let (_reconnect_tx, reconnect_rx) = tokio::sync::broadcast::channel::<Server>(1);
        let (start_tx, start_rx) = oneshot::channel();
        let (params, mut rx) = test_params(16);
        params.access.insert_direct(CHANNEL);
        let user_id = params.user_id;
        let tx = params.tx.clone();

        // Subscriptions are live; an event arrives before the socket queued Ready.
        btx.send(channel_message(CHANNEL, &typing_event())).unwrap();

        let forward = forward_after_start(start_rx, brx, reconnect_rx, &params);
        tokio::pin!(forward);
        // Give the forwarder every chance to run: it must not forward yet.
        tokio::select! {
            biased;
            exit = &mut forward => panic!("forwarding stopped early: {exit:?}"),
            () = tokio::task::yield_now() => {}
        }
        assert!(rx.try_recv().is_err(), "event forwarded before start");

        tx.send(OutboundMsg::Event(ServerEvent::Ready {
            user_id,
            server_time: chrono::Utc::now(),
        }))
        .await
        .unwrap();
        start_tx.send(()).unwrap();

        tokio::select! {
            exit = &mut forward => panic!("forwarding stopped early: {exit:?}"),
            () = async {
                assert!(matches!(
                    rx.recv().await,
                    Some(OutboundMsg::Event(ServerEvent::Ready { .. }))
                ));
                assert!(matches!(
                    rx.recv().await,
                    Some(OutboundMsg::Channel {
                event: ServerEvent::TypingStart { .. },
                ..
            })
                ));
            } => {}
        }
    }

    #[tokio::test]
    async fn forwarding_returns_client_gone_when_start_never_comes() {
        let (_btx, brx) = tokio::sync::broadcast::channel::<PubsubMessage>(8);
        let (_reconnect_tx, reconnect_rx) = tokio::sync::broadcast::channel::<Server>(1);
        let (start_tx, start_rx) = oneshot::channel::<()>();
        let (params, _rx) = test_params(16);
        drop(start_tx);
        assert!(matches!(
            forward_after_start(start_rx, brx, reconnect_rx, &params).await,
            PubsubExit::ClientGone
        ));
    }

    /// A Valkey that accepts connections but never answers.
    async fn hung_valkey_url() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                // Keep the socket open without ever answering.
                tokio::spawn(async move {
                    let _socket = socket;
                    std::future::pending::<()>().await;
                });
            }
        });
        format!("redis://{addr}")
    }

    #[tokio::test]
    async fn subscriber_setup_against_hung_valkey_ends_as_pipeline_failure() {
        let base =
            crate::db::build_redis_client(&hung_valkey_url().await, Duration::from_millis(500))
                .unwrap();
        let subscriber = new_subscriber_client(&base);
        let (params, _rx) = test_params(16);
        let (ready_tx, _ready_rx) = oneshot::channel();
        let (_start_tx, start_rx) = oneshot::channel();

        // Must give up on its own, before the socket's ready timeout.
        let exit = tokio::time::timeout(
            PUBSUB_READY_TIMEOUT,
            handle_pubsub(subscriber.clone(), params, ready_tx, start_rx),
        )
        .await
        .expect("subscriber setup hung while Valkey was unavailable");
        let _ = subscriber.quit().await;

        assert!(
            matches!(
                exit,
                PubsubExit::ConnectFailed | PubsubExit::SubscribeFailed
            ),
            "{exit:?}"
        );
        assert_eq!(exit.close_code(), Some(CLOSE_INTERNAL_ERROR));
    }

    #[test]
    fn subscriber_client_gets_larger_broadcast_capacity() {
        let base =
            crate::db::build_redis_client("redis://127.0.0.1:6379", Duration::from_millis(1234))
                .unwrap();
        assert!(base.perf_config().broadcast_channel_capacity < SUBSCRIBER_BROADCAST_CAPACITY);

        let subscriber = new_subscriber_client(&base);
        assert_eq!(
            subscriber.perf_config().broadcast_channel_capacity,
            SUBSCRIBER_BROADCAST_CAPACITY
        );
        assert!(subscriber.has_reconnect_policy());
        // The command timeout carries over, so a hung Valkey fails the
        // subscriber's commands instead of blocking them.
        assert_eq!(
            subscriber.perf_config().default_command_timeout,
            Duration::from_millis(1234)
        );
        // The shared base client is left untouched.
        assert!(base.perf_config().broadcast_channel_capacity < SUBSCRIBER_BROADCAST_CAPACITY);
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_lookup_gives_up_when_the_database_stalls() {
        let result: Result<(), sqlx::Error> =
            bounded_lookup(AUTH_FRAME_TIMEOUT, std::future::pending()).await;
        assert!(matches!(result, Err(sqlx::Error::PoolTimedOut)));
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_lookup_passes_a_timely_answer_through() {
        let result = bounded_lookup(AUTH_FRAME_TIMEOUT, async { Ok::<_, sqlx::Error>(7) }).await;
        assert_eq!(result.unwrap(), 7);
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_send_gives_up_when_queue_stays_full() {
        let (tx, _rx_never_drained) = mpsc::channel(1);
        send_outbound(&tx, OutboundMsg::Ping).await.unwrap(); // fills the queue
        let started = tokio::time::Instant::now();
        let err = send_outbound(&tx, OutboundMsg::Ping).await.unwrap_err();
        assert!(matches!(err, OutboundSendError::TimedOut));
        assert!(started.elapsed() >= SLOW_CLIENT_SEND_TIMEOUT);
        assert_eq!(PubsubExit::from(err), PubsubExit::SlowClient);
    }

    #[tokio::test]
    async fn bounded_send_reports_closed_queue() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let err = send_outbound(&tx, OutboundMsg::Ping).await.unwrap_err();
        assert!(matches!(err, OutboundSendError::Closed));
        assert_eq!(PubsubExit::from(err), PubsubExit::ClientGone);
    }

    #[tokio::test(start_paused = true)]
    async fn bounded_send_failure_is_recognisable_through_boxed_errors() {
        // handle_client_message returns Box<dyn Error>; the socket loop must
        // still tell an outbound failure apart from an ordinary handler error.
        let (tx, _rx_never_drained) = mpsc::channel(1);
        send_outbound(&tx, OutboundMsg::Ping).await.unwrap();
        let boxed: Box<dyn std::error::Error + Send + Sync> = send_outbound(&tx, OutboundMsg::Ping)
            .await
            .unwrap_err()
            .into();
        assert_eq!(outbound_failure(&*boxed), Some(PubsubExit::SlowClient));
        let other: Box<dyn std::error::Error + Send + Sync> = "bad input".into();
        assert_eq!(outbound_failure(&*other), None);
    }

    /// An access check that kept failing for `FAILURE_CLOSE_AFTER`, reported
    /// by a client request (`admin_subscribe`), ends the socket the way the
    /// socket's own revalidation does.
    #[test]
    fn an_access_check_that_kept_failing_ends_the_socket() {
        let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(AccessCheckFailed);
        assert_eq!(
            outbound_failure(&*boxed),
            Some(PubsubExit::AccessCheckFailed)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_voice_reply_is_an_outbound_failure() {
        let (tx, _rx_never_drained) = mpsc::channel(1);
        send_outbound(&tx, OutboundMsg::Ping).await.unwrap();
        let voice_err: crate::voice::VoiceError = send_outbound(&tx, OutboundMsg::Ping)
            .await
            .unwrap_err()
            .into();
        let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(voice_err);
        assert_eq!(outbound_failure(&*boxed), Some(PubsubExit::SlowClient));

        let other: Box<dyn std::error::Error + Send + Sync> =
            Box::new(crate::voice::VoiceError::NotInChannel);
        assert_eq!(outbound_failure(&*other), None);
    }

    #[test]
    fn close_codes() {
        assert_eq!(PubsubExit::SlowClient.close_code(), Some(1013));
        assert_eq!(PubsubExit::StreamEnded.close_code(), Some(1011));
        assert_eq!(PubsubExit::Lagged.close_code(), Some(1011));
        assert_eq!(PubsubExit::ConnectFailed.close_code(), Some(1011));
        assert_eq!(PubsubExit::SubscribeFailed.close_code(), Some(1011));
        assert_eq!(PubsubExit::ClientGone.close_code(), None);
        assert_eq!(PubsubExit::SessionRevoked.close_code(), Some(1008));
        assert_eq!(PubsubExit::AccountBanned.close_code(), Some(1008));
        assert_eq!(PubsubExit::AccountBanned.close_reason(), "ACCOUNT_BANNED");
    }
}
