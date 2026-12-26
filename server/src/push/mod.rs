//! Mobile push notifications: a provider-agnostic, **content-free** wake-signal
//! dispatcher.
//!
//! A push never carries message text — only a type + routing (`channel_id`, count)
//! — so the transport never sees content. The app wakes and syncs over its
//! normal authenticated (and E2EE-decrypting) channel.
//!
//! Transports (`send_one` dispatches on the subscription's `provider`):
//! - `unifiedpush`: a user-supplied distributor URL. It goes through the shared SSRF guard before
//!   every send, identical to webhooks.
//! - `fcm`: Firebase Cloud Messaging HTTP v1 ([`fcm`]), enabled only when a service account is
//!   configured ([`service::PushService`]). Its hosts are fixed, so the SSRF guard does not apply.
//!
//! Wire format: contract C20 (`dm`, `mention`, `read`) and its "call wake"
//! addendum (`call`, [`call::CallWake`]).
//!
//! Triggers: [`targets::spawn_wake_for_new_message`] resolves recipients of a
//! new message off the request path; [`PushService::notify`] coalesces per
//! (recipient, channel) ([`coalesce`]); [`PushService::notify_read`] sends
//! `read` after a wake; [`call`] wakes callees when a DM call rings and ends.
//! Coalescing state is in memory: **single replica only**.

pub mod call;
pub mod coalesce;
pub mod fcm;
pub mod service;
pub mod targets;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
pub use call::CallWake;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
pub use service::{FollowUpBatch, PushService};
use sqlx::FromRow;
pub use targets::{spawn_wake_for_new_message, wake_targets};
use uuid::Uuid;
use validator::Validate;

use crate::api::AppState;
use crate::auth::AuthUser;

/// A content-free wake signal. `t` is the notification kind; no sender/text.
#[derive(Debug, Clone, Serialize)]
pub struct WakeSignal {
    pub t: &'static str,
    pub channel_id: Uuid,
    pub count: u32,
}

impl WakeSignal {
    pub const fn dm(channel_id: Uuid, count: u32) -> Self {
        Self {
            t: "dm",
            channel_id,
            count,
        }
    }
    pub const fn mention(channel_id: Uuid, count: u32) -> Self {
        Self {
            t: "mention",
            channel_id,
            count,
        }
    }
    /// The channel was read on another device: clear its notification.
    pub const fn read(channel_id: Uuid) -> Self {
        Self {
            t: "read",
            channel_id,
            count: 0,
        }
    }
    /// Whether the transport should deliver this signal with high priority
    /// (wake the device immediately). Only `read` is normal priority.
    #[must_use]
    pub fn is_high_priority(&self) -> bool {
        self.t != "read"
    }
}

/// What a transport needs from a push: the FCM data map (all values strings),
/// the `UnifiedPush` body and the FCM delivery options.
pub trait PushPayload: Send + Sync {
    /// FCM `data`: every value is a string.
    fn fcm_data(&self) -> serde_json::Value;
    /// The `UnifiedPush` request body (JSON).
    fn unifiedpush_body(&self) -> Vec<u8>;
    /// Deliver with high priority (wake the device at once).
    fn high_priority(&self) -> bool;
    /// FCM `android.collapse_key`.
    fn collapse_key(&self) -> String;
    /// FCM `android.ttl`.
    fn ttl(&self) -> &'static str;
}

impl PushPayload for WakeSignal {
    fn fcm_data(&self) -> serde_json::Value {
        serde_json::json!({
            "t": self.t,
            "channel_id": self.channel_id.to_string(),
            "count": self.count.to_string(),
        })
    }

    fn unifiedpush_body(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    fn high_priority(&self) -> bool {
        self.is_high_priority()
    }

    fn collapse_key(&self) -> String {
        self.channel_id.to_string()
    }

    fn ttl(&self) -> &'static str {
        "86400s"
    }
}

/// A stored push subscription (one row per device).
///
/// `Debug` is hand-written: `endpoint` (an FCM registration token or a
/// `UnifiedPush` URL) and the keys are secrets and never printed.
#[derive(Clone, FromRow, Serialize, utoipa::ToSchema)]
pub struct PushSubscription {
    pub id: Uuid,
    #[serde(skip)]
    pub user_id: Uuid,
    pub provider: String,
    pub endpoint: String,
    #[serde(skip)]
    pub public_key: Option<String>,
    #[serde(skip)]
    pub auth_key: Option<String>,
    pub device_label: Option<String>,
    pub created_at: DateTime<Utc>,
    pub last_used_at: Option<DateTime<Utc>>,
    /// Stable per-installation id (not a secret); `None` for older clients.
    pub device_id: Option<Uuid>,
}

impl std::fmt::Debug for PushSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PushSubscription")
            .field("id", &self.id)
            .field("user_id", &self.user_id)
            .field("provider", &self.provider)
            .field("device_label", &self.device_label)
            .field("device_id", &self.device_id)
            .field("created_at", &self.created_at)
            .field("last_used_at", &self.last_used_at)
            .finish_non_exhaustive()
    }
}

/// Outcome of a single send.
#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    /// The endpoint is dead (404/410) — prune the subscription.
    Gone,
    /// Transient/other failure — keep the subscription, try again next time.
    Failed,
}

// ============================================================================
// Dispatch
// ============================================================================

/// Deliver a wake signal to every subscription of `user_id`.
///
/// Subscriptions that report `Gone` are pruned; successful ones get
/// `last_used_at` updated (both only while the row still has the provider and
/// address the send went to).
///
/// # Errors
/// Loading the user's subscriptions failed.
pub async fn deliver(
    state: &AppState,
    user_id: Uuid,
    signal: &WakeSignal,
) -> Result<(), sqlx::Error> {
    deliver_with(&state.db, &state.push, user_id, signal).await
}

/// [`deliver`] for any payload, without an [`AppState`] (call wakes run from
/// the call service, which holds only the pool and the push service).
///
/// # Errors
/// Loading the user's subscriptions failed.
pub async fn deliver_with<P: PushPayload>(
    db: &sqlx::PgPool,
    push: &PushService,
    user_id: Uuid,
    signal: &P,
) -> Result<(), sqlx::Error> {
    deliver_with_report(db, push, user_id, signal)
        .await
        .map(|_| ())
}

/// The provider kinds of the subscriptions a [`deliver_with_report`] could
/// not reach (refused, failed or timed out; a dead subscription that was
/// removed is not counted). No addresses, no payload.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeliveryReport {
    pub failed_providers: Vec<&'static str>,
}

/// [`deliver_with`], also saying which providers failed.
///
/// All subscriptions are sent to at the same time; the call ends when the
/// slowest one answered or timed out, so an address that never answers does
/// not keep another device from its push.
///
/// # Errors
/// Loading the user's subscriptions failed.
pub async fn deliver_with_report<P: PushPayload>(
    db: &sqlx::PgPool,
    push: &PushService,
    user_id: Uuid,
    signal: &P,
) -> Result<DeliveryReport, sqlx::Error> {
    let mut report = DeliveryReport::default();
    let subs: Vec<PushSubscription> = sqlx::query_as(
        "SELECT id, user_id, provider, endpoint, public_key, auth_key, device_label,
                created_at, last_used_at, device_id
         FROM push_subscriptions WHERE user_id = $1
         ORDER BY COALESCE(last_used_at, created_at) DESC, id",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;

    let deliveries =
        futures::future::join_all(subs.iter().map(|sub| send_one(push, sub, signal))).await;
    for (sub, delivery) in subs.into_iter().zip(deliveries) {
        crate::observability::metrics::record_push_delivery(
            provider_label(&sub.provider),
            match delivery {
                Delivery::Sent => "sent",
                Delivery::Gone => "gone",
                Delivery::Failed => "failed",
            },
        );
        // The answer is about this provider and address only: a row that
        // moved to a new address meanwhile (same install, same row) is left
        // alone.
        match delivery {
            Delivery::Gone => {
                let _ = sqlx::query(
                    "DELETE FROM push_subscriptions WHERE id = $1 AND provider = $2 AND endpoint = $3",
                )
                .bind(sub.id)
                .bind(&sub.provider)
                .bind(&sub.endpoint)
                .execute(db)
                .await;
            }
            Delivery::Sent => {
                let _ = sqlx::query(
                    "UPDATE push_subscriptions SET last_used_at = NOW()
                      WHERE id = $1 AND provider = $2 AND endpoint = $3",
                )
                .bind(sub.id)
                .bind(&sub.provider)
                .bind(&sub.endpoint)
                .execute(db)
                .await;
            }
            Delivery::Failed => report.failed_providers.push(provider_label(&sub.provider)),
        }
    }
    Ok(report)
}

/// Bounded metric label for a provider string read from the database.
fn provider_label(provider: &str) -> &'static str {
    match provider {
        "unifiedpush" => "unifiedpush",
        "fcm" => "fcm",
        _ => "other",
    }
}

/// Send to one subscription, dispatching on its provider. New providers (APNs)
/// add a match arm here.
async fn send_one<P: PushPayload>(
    push: &PushService,
    sub: &PushSubscription,
    signal: &P,
) -> Delivery {
    // A user-supplied endpoint (UnifiedPush) must be validated (https only,
    // SSRF guard, pinned client) before sending. FCM talks to fixed hosts.
    match sub.provider.as_str() {
        "unifiedpush" => send_unifiedpush(&sub.endpoint, signal).await,
        "fcm" => {
            if let Some(client) = push.fcm() {
                client.send(&sub.endpoint, signal).await
            } else {
                // Keep the row: FCM may be configured again later.
                // debug: this fires once per fcm row on every delivery.
                tracing::debug!("push: fcm subscription but FCM is not configured; skipping");
                Delivery::Failed
            }
        }
        other => {
            tracing::warn!(provider = %other, "unknown push provider; skipping");
            Delivery::Failed
        }
    }
}

fn endpoint_is_https(endpoint: &str) -> bool {
    reqwest::Url::parse(endpoint).is_ok_and(|u| u.scheme() == "https")
}

/// `UnifiedPush`: POST the content-free JSON to the distributor endpoint. The
/// endpoint is user-supplied, so it goes through the SSRF guard (private-IP /
/// DNS-rebind protection) before the request — identical to webhook delivery.
async fn send_unifiedpush<P: PushPayload>(endpoint: &str, signal: &P) -> Delivery {
    // Legacy rows may hold plain-http endpoints; never deliver to them and let
    // the caller prune the subscription.
    if !endpoint_is_https(endpoint) {
        tracing::warn!("push endpoint is not https; dropping subscription");
        return Delivery::Gone;
    }
    // SSRF guard: reject internal/private targets and connect only to the
    // address that passed validation; redirects are never followed.
    let verified = match crate::webhooks::ssrf::verify_resolved_ip(endpoint).await {
        Ok(v) => v,
        Err(crate::webhooks::ssrf::SsrfError::Blocked(_)) => {
            // Malformed or private/reserved target: it will never become valid,
            // so let the caller prune the subscription.
            tracing::warn!("push endpoint blocked by SSRF guard; dropping subscription");
            return Delivery::Gone;
        }
        Err(crate::webhooks::ssrf::SsrfError::Resolution(_)) => {
            tracing::warn!("push endpoint could not be resolved; will retry later");
            return Delivery::Failed;
        }
    };
    let Ok(client) =
        crate::webhooks::ssrf::pinned_client(&verified, std::time::Duration::from_secs(10))
    else {
        return Delivery::Failed;
    };

    let body = signal.unifiedpush_body();
    match client
        .post(endpoint)
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await
    {
        Ok(resp) => {
            let status = resp.status();
            if status == reqwest::StatusCode::NOT_FOUND || status == reqwest::StatusCode::GONE {
                Delivery::Gone
            } else if status.is_redirection() {
                tracing::warn!("push endpoint answered with a redirect; not followed");
                Delivery::Failed
            } else if status.is_success() {
                Delivery::Sent
            } else {
                Delivery::Failed
            }
        }
        Err(_) => Delivery::Failed,
    }
}

// ============================================================================
// Subscription CRUD (user-scoped)
// ============================================================================

#[derive(Debug, thiserror::Error)]
pub enum PushError {
    #[error("Subscription not found")]
    NotFound,
    #[error("Validation failed: {0}")]
    Validation(String),
    #[error("Push provider unavailable")]
    ProviderUnavailable,
    /// A sign-in rule (`FULL_SESSION_REQUIRED`, or `INVALID_TOKEN` when the
    /// caller's session ended meanwhile), answered exactly as the auth module does.
    #[error(transparent)]
    Auth(#[from] crate::auth::AuthError),
    #[error("Database error")]
    Database(#[from] sqlx::Error),
}

impl IntoResponse for PushError {
    fn into_response(self) -> Response {
        if let Self::Auth(e) = self {
            return e.into_response();
        }
        if let Self::Database(e) = &self {
            tracing::error!(error = %e, "Push subscription database operation failed");
        }
        let (status, code, msg) = match &self {
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                "SUBSCRIPTION_NOT_FOUND",
                self.to_string(),
            ),
            Self::Validation(_) => (
                StatusCode::BAD_REQUEST,
                "VALIDATION_ERROR",
                self.to_string(),
            ),
            Self::ProviderUnavailable => (
                StatusCode::BAD_REQUEST,
                "PUSH_PROVIDER_UNAVAILABLE",
                self.to_string(),
            ),
            Self::Database(_) | Self::Auth(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "INTERNAL_ERROR",
                "Database error".to_string(),
            ),
        };
        (
            status,
            Json(serde_json::json!({ "error": code, "message": msg })),
        )
            .into_response()
    }
}

#[derive(Debug, Deserialize, Validate, utoipa::ToSchema)]
pub struct CreateSubscriptionRequest {
    #[validate(length(min = 1, max = 32))]
    pub provider: String,
    #[validate(length(min = 1, max = 2048))]
    pub endpoint: String,
    pub public_key: Option<String>,
    pub auth_key: Option<String>,
    #[validate(length(max = 64))]
    pub device_label: Option<String>,
    /// Stable per-installation id (C19). Optional for older clients.
    pub device_id: Option<Uuid>,
}

/// Maximum push subscriptions kept per user; least recently used are pruned.
pub const MAX_SUBSCRIPTIONS_PER_USER: i64 = 10;

/// Maximum push subscriptions one chat-only session holds; its least
/// recently used are pruned.
pub const MAX_SUBSCRIPTIONS_PER_CHAT_ONLY_SESSION: i64 = 2;

/// SQL condition (alias `p`): the row is a key phone's, i.e. its install id is
/// the install of an active or pending key device of the same account. Such a
/// row belongs to the device: no session end touches it, it goes with the
/// device's revocation, and only a full session may register, overwrite or
/// delete it.
macro_rules! key_phone_row {
    () => {
        "(p.device_id IS NOT NULL AND EXISTS (SELECT 1 FROM approval_devices kd
            WHERE kd.user_id = p.user_id AND kd.device_id = p.device_id
              AND kd.state IN ('active', 'pending')))"
    };
}

/// SQL condition (alias `p`): the row may be overwritten or deleted by the
/// chat-only session `$sid`: it is not a key phone's row, and it is that
/// session's own row, has no owner, or its owning session is no longer live.
/// Takes the session id as the placeholder given in `sid`.
macro_rules! takeable_by {
    ($sid:literal) => {
        concat!(
            "(NOT ",
            key_phone_row!(),
            " AND (p.session_id IS NULL OR p.session_id = ",
            $sid,
            " OR NOT EXISTS (SELECT 1 FROM sessions s WHERE s.id = p.session_id AND ",
            crate::live_clause!(),
            ")))"
        )
    };
}

/// FCM registration token shape (C19).
fn is_valid_fcm_token(token: &str) -> bool {
    (20..=2048).contains(&token.len())
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b':' | b'-'))
}

/// Public FCM settings the Android app compares with its baked-in project.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct FcmPublicConfig {
    pub project_id: String,
}

/// Response of `GET /api/me/push-subscriptions/config` (C18).
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct PushConfigResponse {
    pub providers: Vec<&'static str>,
    pub fcm: Option<FcmPublicConfig>,
}

/// `GET /api/me/push-subscriptions/config` — which transports this server offers.
pub async fn get_config(
    State(state): State<AppState>,
    _auth: AuthUser,
) -> Json<PushConfigResponse> {
    match state.push.fcm() {
        Some(fcm) => Json(PushConfigResponse {
            providers: vec!["fcm", "unifiedpush"],
            fcm: Some(FcmPublicConfig {
                project_id: fcm.project_id().to_string(),
            }),
        }),
        None => Json(PushConfigResponse {
            providers: vec!["unifiedpush"],
            fcm: None,
        }),
    }
}

/// `POST /api/me/push-subscriptions` — register (upsert) a device.
///
/// The row belongs to the caller's session. A chat-only caller may not
/// overwrite or (through the same endpoint) delete another live session's
/// row: 403 `FULL_SESSION_REQUIRED`, nothing changed.
pub async fn create_subscription(
    State(state): State<AppState>,
    auth: AuthUser,
    Json(body): Json<CreateSubscriptionRequest>,
) -> Result<(StatusCode, Json<PushSubscription>), PushError> {
    body.validate()
        .map_err(|e| PushError::Validation(crate::validation::format_validation_errors(&e)))?;

    // Byte length, for every provider: the validator above counts chars, but
    // the btree index limit applies to bytes.
    if body.endpoint.len() > 2048 {
        return Err(PushError::Validation("endpoint is too long".into()));
    }

    match body.provider.as_str() {
        "unifiedpush" => {
            let parsed = reqwest::Url::parse(&body.endpoint)
                .map_err(|_| PushError::Validation("endpoint must be a valid URL".into()))?;
            if parsed.scheme() != "https" {
                return Err(PushError::Validation("endpoint must use https".into()));
            }
            match parsed.host_str() {
                Some(h) if !crate::webhooks::ssrf::is_blocked_host(h) => {}
                _ => return Err(PushError::Validation("endpoint host is not allowed".into())),
            }
        }
        "fcm" => {
            if state.push.fcm().is_none() {
                return Err(PushError::ProviderUnavailable);
            }
            // The token is a secret: the message never echoes it.
            if !is_valid_fcm_token(&body.endpoint) {
                return Err(PushError::Validation(
                    "invalid FCM registration token".into(),
                ));
            }
        }
        _ => return Err(PushError::Validation("unsupported push provider".into())),
    }

    let mut tx = state.db.begin().await?;
    // Serialize registrations per user (cap race, same-endpoint races).
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 65))")
        .bind(auth.id)
        .execute(&mut *tx)
        .await?;
    // Serialize the same endpoint across users (always after the user lock).
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text || ':' || $2, 67))")
        .bind(&body.provider)
        .bind(&body.endpoint)
        .execute(&mut *tx)
        .await?;
    // The caller's session must still be live, and stays so until commit: a
    // session that is being ended either waits for this registration (and
    // then deletes the row with its other rows) or has ended already.
    let sid = auth
        .session_id
        .ok_or(crate::auth::AuthError::InvalidToken)?;
    let live: Option<Uuid> = sqlx::query_scalar(concat!(
        "SELECT s.id FROM sessions s WHERE s.id = $1 AND s.user_id = $2 AND ",
        crate::live_clause!(),
        " FOR SHARE"
    ))
    .bind(sid)
    .bind(auth.id)
    .fetch_optional(&mut *tx)
    .await?;
    if live.is_none() {
        return Err(crate::auth::AuthError::InvalidToken.into());
    }
    let chat_only = auth.assurance() != crate::auth::assurance::Assurance::Full;
    if chat_only {
        // A key phone's install id is out of reach, also before its row
        // exists: only a full session registers for a key phone.
        if let Some(device_id) = body.device_id {
            let key_phone: bool = sqlx::query_scalar(concat!(
                "SELECT EXISTS (SELECT 1 FROM (SELECT $1::uuid AS user_id, $2::uuid AS device_id) p
                  WHERE ",
                key_phone_row!(),
                ")"
            ))
            .bind(auth.id)
            .bind(device_id)
            .fetch_one(&mut *tx)
            .await?;
            if key_phone {
                return Err(crate::auth::AuthError::FullSessionRequired.into());
            }
        }
        // Rows of this user that the upsert would overwrite or delete: the
        // same install id, or the same endpoint. Another live session's row
        // is out of reach; nothing is changed.
        let foreign: bool = sqlx::query_scalar(concat!(
            "SELECT EXISTS (SELECT 1 FROM push_subscriptions p
              WHERE p.user_id = $1
                AND (p.endpoint = $2 OR ($3::uuid IS NOT NULL AND p.device_id = $3))
                AND NOT ",
            takeable_by!("$4"),
            ")"
        ))
        .bind(auth.id)
        .bind(&body.endpoint)
        .bind(body.device_id)
        .bind(sid)
        .fetch_one(&mut *tx)
        .await?;
        if foreign {
            return Err(crate::auth::AuthError::FullSessionRequired.into());
        }
    }
    // A handed-down phone: the same (provider, endpoint) under other users is
    // removed. Matching only on the endpoint proves possession; a device_id is
    // client-asserted and never triggers cross-user deletes.
    sqlx::query(
        "DELETE FROM push_subscriptions
         WHERE provider = $1 AND endpoint = $2 AND user_id <> $3",
    )
    .bind(&body.provider)
    .bind(&body.endpoint)
    .bind(auth.id)
    .execute(&mut *tx)
    .await?;
    let sub: PushSubscription = if let Some(device_id) = body.device_id {
        // A device holds exactly one subscription per user.
        sqlx::query(
            "DELETE FROM push_subscriptions
             WHERE user_id = $1 AND endpoint = $2 AND device_id IS DISTINCT FROM $3",
        )
        .bind(auth.id)
        .bind(&body.endpoint)
        .bind(device_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query_as(
            "INSERT INTO push_subscriptions
                 (user_id, provider, endpoint, public_key, auth_key, device_label, device_id,
                  session_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (user_id, device_id) WHERE device_id IS NOT NULL DO UPDATE SET
                 provider = EXCLUDED.provider, endpoint = EXCLUDED.endpoint,
                 public_key = EXCLUDED.public_key, auth_key = EXCLUDED.auth_key,
                 device_label = EXCLUDED.device_label, session_id = EXCLUDED.session_id
             RETURNING id, user_id, provider, endpoint, public_key, auth_key, device_label,
                       created_at, last_used_at, device_id",
        )
        .bind(auth.id)
        .bind(&body.provider)
        .bind(&body.endpoint)
        .bind(&body.public_key)
        .bind(&body.auth_key)
        .bind(&body.device_label)
        .bind(device_id)
        .bind(sid)
        .fetch_one(&mut *tx)
        .await?
    } else {
        sqlx::query_as(
            "INSERT INTO push_subscriptions
                 (user_id, provider, endpoint, public_key, auth_key, device_label, session_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (user_id, endpoint) DO UPDATE SET
                 provider = EXCLUDED.provider, public_key = EXCLUDED.public_key,
                 auth_key = EXCLUDED.auth_key, device_label = EXCLUDED.device_label,
                 session_id = EXCLUDED.session_id
             RETURNING id, user_id, provider, endpoint, public_key, auth_key, device_label,
                       created_at, last_used_at, device_id",
        )
        .bind(auth.id)
        .bind(&body.provider)
        .bind(&body.endpoint)
        .bind(&body.public_key)
        .bind(&body.auth_key)
        .bind(&body.device_label)
        .bind(sid)
        .fetch_one(&mut *tx)
        .await?
    };

    if chat_only {
        // A chat-only session holds at most a few rows: its most recently
        // used ones and the row just written.
        sqlx::query(concat!(
            "DELETE FROM push_subscriptions WHERE id IN (
                 SELECT p.id FROM push_subscriptions p
                  WHERE p.user_id = $1 AND p.session_id = $2 AND p.id <> $3 AND NOT ",
            key_phone_row!(),
            "
                  ORDER BY COALESCE(p.last_used_at, p.created_at) DESC, p.id
                 OFFSET $4)"
        ))
        .bind(auth.id)
        .bind(sid)
        .bind(sub.id)
        .bind(MAX_SUBSCRIPTIONS_PER_CHAT_ONLY_SESSION - 1)
        .execute(&mut *tx)
        .await?;
    }
    // Keep the most recently used rows; the row just written is never pruned,
    // and a chat-only caller never prunes another live session's row (it then
    // takes the least recently used of the rest, or leaves the user over the
    // cap for a while: each chat-only session holds at most a few rows).
    sqlx::query(concat!(
        "DELETE FROM push_subscriptions WHERE id IN (
             SELECT p.id FROM push_subscriptions p
              WHERE p.user_id = $1 AND p.id <> $2 AND (NOT $4 OR ",
        takeable_by!("$5"),
        ")
              ORDER BY COALESCE(p.last_used_at, p.created_at) ASC, p.id DESC
              LIMIT GREATEST(
                  (SELECT COUNT(*) FROM push_subscriptions WHERE user_id = $1 AND id <> $2) - $3,
                  0))"
    ))
    .bind(auth.id)
    .bind(sub.id)
    .bind(MAX_SUBSCRIPTIONS_PER_USER - 1)
    .bind(chat_only)
    .bind(sid)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    Ok((StatusCode::CREATED, Json(sub)))
}

/// `GET /api/me/push-subscriptions` — list the caller's devices (full session).
pub async fn list_subscriptions(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<Vec<PushSubscription>>, PushError> {
    let subs: Vec<PushSubscription> = sqlx::query_as(
        "SELECT id, user_id, provider, endpoint, public_key, auth_key, device_label,
                created_at, last_used_at, device_id
         FROM push_subscriptions WHERE user_id = $1 ORDER BY created_at DESC",
    )
    .bind(auth.id)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(subs))
}

/// `DELETE /api/me/push-subscriptions/{id}` — unregister (own device only, full
/// session).
pub async fn delete_subscription(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(sub_id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, PushError> {
    let affected = sqlx::query("DELETE FROM push_subscriptions WHERE id = $1 AND user_id = $2")
        .bind(sub_id)
        .bind(auth.id)
        .execute(&state.db)
        .await?
        .rows_affected();
    if affected == 0 {
        return Err(PushError::NotFound);
    }
    Ok(Json(serde_json::json!({ "deleted": true, "id": sub_id })))
}

/// `DELETE /api/me/push-subscriptions/device/{device_id}` — unregister a device.
///
/// Own rows only; always 204, also when nothing matched. A chat-only caller
/// deletes only rows it may take (its own, without owner, or of a session that
/// is no longer live); another live session's row is skipped.
pub async fn delete_device(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(device_id): Path<Uuid>,
) -> Result<StatusCode, PushError> {
    let chat_only = auth.assurance() != crate::auth::assurance::Assurance::Full;
    sqlx::query(concat!(
        "DELETE FROM push_subscriptions p
          WHERE p.device_id = $1 AND p.user_id = $2 AND (NOT $3 OR ",
        takeable_by!("$4"),
        ")"
    ))
    .bind(device_id)
    .bind(auth.id)
    .bind(chat_only)
    .bind(auth.session_id)
    .execute(&state.db)
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Delete every push subscription of one install of `user_id` (a revoked
/// key device, after its last notice; C19 amendment 3 in C26).
///
/// Nothing is deleted when the install was set up as a key device again in
/// the meantime: the row is then the new device's.
///
/// # Errors
/// The delete failed.
pub async fn delete_device_subscriptions(
    db: &sqlx::PgPool,
    user_id: Uuid,
    device_id: Uuid,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(concat!(
        "DELETE FROM push_subscriptions p WHERE p.device_id = $1 AND p.user_id = $2 AND NOT ",
        key_phone_row!()
    ))
    .bind(device_id)
    .bind(user_id)
    .execute(db)
    .await?
    .rows_affected())
}

/// Delete the push subscriptions owned by `sids`, which just ended (in the
/// transaction that ends them, for every end reason).
///
/// A key phone's row (install of an active or pending key device of the
/// account) is never touched: it belongs to the device and goes with the
/// device's revocation. With `device_revoked` (the sessions ended because an
/// authenticator was revoked, and that device is already marked revoked), a
/// key-device session's rows of its own install stay as well: the revocation
/// decides about them (deleted after the removed phone's last notice, or at
/// once when revoked for cause; kept when the same install is set up again).
///
/// # Errors
/// The delete failed.
pub async fn delete_for_ended_sessions(
    conn: &mut sqlx::PgConnection,
    sids: &[Uuid],
    device_revoked: bool,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(concat!(
        "DELETE FROM push_subscriptions p
          WHERE p.session_id = ANY($1)
            AND NOT ",
        key_phone_row!(),
        "
            AND NOT ($2 AND p.device_id IS NOT NULL AND EXISTS (
                SELECT 1 FROM sessions s
                  JOIN approval_devices d ON d.id = s.authenticator_id
                 WHERE s.id = p.session_id AND s.authenticator_type = 'key_device'
                   AND d.user_id = p.user_id AND d.device_id = p.device_id))"
    ))
    .bind(sids)
    .bind(device_revoked)
    .execute(&mut *conn)
    .await?
    .rows_affected())
}

/// "End all other sessions": delete every row of `user_id` that is neither a
/// key phone's row nor owned by `keep` (the acting session), whoever owns it,
/// in the caller's transaction.
///
/// # Errors
/// The delete failed.
pub async fn delete_all_but_session_tx(
    conn: &mut sqlx::PgConnection,
    user_id: Uuid,
    keep: Uuid,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(concat!(
        "DELETE FROM push_subscriptions p
          WHERE p.user_id = $1 AND p.session_id IS DISTINCT FROM $2 AND NOT ",
        key_phone_row!()
    ))
    .bind(user_id)
    .bind(keep)
    .execute(&mut *conn)
    .await?
    .rows_affected())
}

/// A device-key sign-in on `install` takes over the install's rows.
///
/// The rows of `user_id` that belonged to an earlier session of a key device
/// of that install (or to no session) now belong to `sid`. The app does not
/// register again while its local record is fresh, so the rows must follow
/// the new session. A row another session registered under that install id
/// stays with it.
///
/// # Errors
/// The update failed.
pub async fn adopt_install_rows(
    conn: &mut sqlx::PgConnection,
    user_id: Uuid,
    install: Uuid,
    sid: Uuid,
) -> Result<u64, sqlx::Error> {
    Ok(sqlx::query(
        "UPDATE push_subscriptions p SET session_id = $3
          WHERE p.user_id = $1 AND p.device_id = $2
            AND (p.session_id IS NULL OR EXISTS (
                SELECT 1 FROM sessions s
                  JOIN approval_devices d ON d.id = s.authenticator_id
                 WHERE s.id = p.session_id AND s.authenticator_type = 'key_device'
                   AND d.user_id = $1 AND d.device_id = $2))",
    )
    .bind(user_id)
    .bind(install)
    .bind(sid)
    .execute(&mut *conn)
    .await?
    .rows_affected())
}

/// Delete every push subscription of one install of `user_id` in the
/// caller's transaction (a key device revoked for cause).
///
/// # Errors
/// The delete failed.
pub async fn delete_device_subscriptions_tx(
    conn: &mut sqlx::PgConnection,
    user_id: Uuid,
    device_id: Uuid,
) -> Result<u64, sqlx::Error> {
    Ok(
        sqlx::query("DELETE FROM push_subscriptions WHERE device_id = $1 AND user_id = $2")
            .bind(device_id)
            .bind(user_id)
            .execute(&mut *conn)
            .await?
            .rows_affected(),
    )
}

/// Router mounted at `/api/me/push-subscriptions`.
///
/// Listing and deleting by id need a full session (C27): a chat-only session
/// neither learns nor removes the other installs' rows. Registering and
/// deleting by install id stay open to every session, under the ownership
/// rules of [`create_subscription`] and [`delete_device`].
pub fn router() -> axum::Router<AppState> {
    use axum::handler::Handler;
    use axum::middleware::from_fn;
    use axum::routing::{delete, get};

    use crate::auth::guards::require_full_session;
    axum::Router::new()
        .route(
            "/",
            get(list_subscriptions.layer(from_fn(require_full_session))).post(create_subscription),
        )
        .route("/config", get(get_config))
        .route("/device/{device_id}", delete(delete_device))
        .route(
            "/{id}",
            delete(delete_subscription.layer(from_fn(require_full_session))),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::voice::call::EndReason;

    #[tokio::test]
    async fn non_https_endpoint_is_gone() {
        let sig = WakeSignal::dm(Uuid::nil(), 1);
        assert!(matches!(
            send_unifiedpush("http://push.example/x", &sig).await,
            Delivery::Gone
        ));
        assert!(matches!(
            send_unifiedpush("not a url", &sig).await,
            Delivery::Gone
        ));
    }

    #[tokio::test]
    async fn private_endpoint_is_gone() {
        let sig = WakeSignal::dm(Uuid::nil(), 1);
        for ep in [
            "https://127.0.0.1/x",
            "https://10.0.0.5/x",
            "https://[::1]/x",
            "https://[ff02::1]/x",
        ] {
            assert!(
                matches!(send_unifiedpush(ep, &sig).await, Delivery::Gone),
                "{ep} must be pruned"
            );
        }
    }

    #[test]
    fn wake_signal_is_content_free() {
        let sig = WakeSignal::dm(Uuid::nil(), 3);
        let v = serde_json::to_value(&sig).unwrap();
        assert_eq!(v["t"], "dm");
        assert_eq!(v["count"], 3);
        assert!(v.get("channel_id").is_some());
        let obj = v.as_object().unwrap();
        assert_eq!(
            obj.len(),
            3,
            "wake signal must carry ONLY t/channel_id/count"
        );
        assert!(obj.get("content").is_none());
        assert!(obj.get("body").is_none());
        assert!(obj.get("sender").is_none());
    }

    #[test]
    fn subscription_debug_omits_endpoint_and_keys() {
        let sub = PushSubscription {
            id: Uuid::nil(),
            user_id: Uuid::nil(),
            provider: "fcm".into(),
            endpoint: "SENTINEL-FCM-TOKEN-1234".into(),
            public_key: Some("SENTINEL-PUBLIC-KEY".into()),
            auth_key: Some("SENTINEL-AUTH-KEY".into()),
            device_label: Some("Pixel".into()),
            created_at: Utc::now(),
            last_used_at: None,
            device_id: Some(Uuid::nil()),
        };
        let dbg = format!("{sub:?}");
        assert!(!dbg.contains("SENTINEL"), "{dbg}");
        assert!(dbg.contains("fcm") && dbg.contains("Pixel"));
    }

    #[test]
    fn wake_signal_kinds() {
        assert_eq!(WakeSignal::mention(Uuid::nil(), 2).t, "mention");
        let read = WakeSignal::read(Uuid::nil());
        assert_eq!((read.t, read.count), ("read", 0));
        assert!(!read.is_high_priority());
        assert!(WakeSignal::dm(Uuid::nil(), 1).is_high_priority());
        assert!(WakeSignal::mention(Uuid::nil(), 1).is_high_priority());
    }

    #[test]
    fn unifiedpush_call_body_is_the_contract_json() {
        let (ch, call, caller) = (Uuid::now_v7(), Uuid::now_v7(), Uuid::now_v7());
        let ringing: serde_json::Value =
            serde_json::from_slice(&CallWake::ringing(ch, call, caller).unifiedpush_body())
                .unwrap();
        assert_eq!(
            ringing,
            serde_json::json!({
                "t": "call",
                "channel_id": ch.to_string(),
                "call_id": call.to_string(),
                "caller_id": caller.to_string(),
                "call_state": "ringing",
            })
        );
        let ended: serde_json::Value = serde_json::from_slice(
            &CallWake::ended(ch, call, caller, EndReason::AllDeclined).unifiedpush_body(),
        )
        .unwrap();
        assert_eq!(ended["call_state"], "ended");
        assert_eq!(ended["reason"], "all_declined");
        assert_eq!(ended["caller_id"], caller.to_string());
        assert_eq!(ended.as_object().unwrap().len(), 6, "{ended}");
        // Message wakes keep their body (count is a number for UnifiedPush).
        let dm: serde_json::Value =
            serde_json::from_slice(&WakeSignal::dm(ch, 2).unifiedpush_body()).unwrap();
        assert_eq!(
            dm,
            serde_json::json!({"t": "dm", "channel_id": ch.to_string(), "count": 2})
        );
    }
}
