//! Self-service recovery (F6) and the fresh-OIDC request factor.
//!
//! Order (B.5): the start budget (3 `self` starts per account per delay
//! period, checked before any code is consumed) → the recovery code (an
//! invalid one answers like an unknown user, after the same lookups, and counts
//! nothing per account) → the valid code is consumed and the start counted →
//! the second factor (password `active`, TOTP in any state, or a fresh OIDC
//! sign-in); a failed second factor → 401 `REQUEST_FACTOR_INVALID
//! {recovery_codes_left}`. A start with a password takes a place for its
//! check (`auth::kdf`) before all of this, so a busy answer depends on neither
//! the name nor the code, and nothing is consumed or counted.

use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::core::{self, NewRequest, Purpose, RequestKind, StartedRequest};
use super::types::{StartFactor, StartRequest};
use crate::api::AppState;
use crate::auth::ctx::AuthCtx;
use crate::auth::error::{AuthError, AuthResult};
use crate::auth::factors::{self, Factor, FactorRef, FactorState};
use crate::auth::kdf;

/// `self` starts per account per delay period (B.5).
pub const STARTS_PER_PERIOD: i64 = 3;

/// A fresh OIDC sign-in usable as a request factor.
#[derive(Debug, Clone)]
pub struct OidcFactor {
    pub user_id: Uuid,
    /// The linked identity (`user_identities.id`) that signed in.
    pub identity_id: Uuid,
    pub auth_time: DateTime<Utc>,
}

/// Start a recovery request (F6).
pub async fn start_recovery(
    state: &AppState,
    ctx: &AuthCtx<'_>,
    body: &StartRequest,
) -> AuthResult<StartedRequest> {
    let neutral = || AuthError::InvalidCredentials;
    let code = body.recovery_code.as_deref().unwrap_or("");
    // The request's shape first: no answer depends on the account (B.5).
    let lost_all = match body.lost.as_deref() {
        None | Some("none") => false,
        Some("all_key_devices") => true,
        Some(_) => {
            return Err(AuthError::Validation(
                "lost: none or all_key_devices".into(),
            ))
        }
    };
    // What cannot be a code by its form needs neither a place nor a lookup.
    if !crate::auth::recovery_codes::is_well_formed(code) {
        return Err(neutral());
    }
    // The place for a password check before any lookup and before the account
    // locks below; held until the check (dropped on every earlier answer).
    let place = match &body.second {
        Some(StartFactor::Password { .. }) => Some(
            crate::auth::login::admit_password(
                ctx.redis,
                &crate::ratelimit::account::CounterKey::password(&body.username),
                kdf::Lane::RequestStart,
            )
            .await?,
        ),
        _ => None,
    };
    let user = crate::db::find_user_by_username(&state.db, &body.username)
        .await?
        .filter(|u| !u.is_system);
    // The same lookups for every name: an unknown one goes through them with
    // an id that has no codes.
    let account = user.as_ref().map_or_else(Uuid::nil, |u| u.id);
    let banned = crate::auth::queries::is_user_globally_banned(&state.db, account).await?;
    // The code first, without any lock; an invalid one is the neutral answer
    // for every account. A banned account starts nothing.
    let found = crate::auth::recovery_codes::find(&state.db, ctx.hmac_key(), account, code).await?;
    let (Some(user), false, Some((code_id, code_generation))) = (user, banned, found) else {
        return Err(neutral());
    };
    // B.5: the second factor's try is reserved inside the transaction,
    // right before its check; a refusal rolls back, so the code is not
    // consumed and the start not counted.
    let mut tx = state.db.begin().await?;
    // The subject with every possible canceller (Codex M7).
    crate::approvals::transition::lock_for_start(&mut tx, user.id, &[])
        .await
        .map_err(|e| match e {
            crate::approvals::transition::TransitionError::Db(d) => AuthError::Database(d),
            _ => AuthError::ServiceUnavailable,
        })?;
    // The credentials under the lock (Codex B2).
    let (hash_now, secret_now): (Option<String>, Option<String>) =
        sqlx::query_as("SELECT password_hash, mfa_secret FROM users WHERE id = $1")
            .bind(user.id)
            .fetch_one(&mut *tx)
            .await?;
    // 1. The start budget, before the code is consumed.
    let starts: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM account_request_starts
          WHERE user_id = $1 AND started_at > NOW() - make_interval(hours => $2)",
    )
    .bind(user.id)
    .bind(i32::try_from(ctx.config.account_request_delay_hours).unwrap_or(24))
    .fetch_one(&mut *tx)
    .await?;
    if starts >= STARTS_PER_PERIOD {
        tracing::warn!(user_id = %user.id, "recovery start budget exhausted (B.5)");
        return Err(neutral());
    }
    // 2. The code, consumed by id while unused and current.
    if !crate::auth::recovery_codes::consume_id_tx(&mut tx, user.id, code_id, code_generation)
        .await?
    {
        return Err(neutral());
    }
    sqlx::query("INSERT INTO account_request_starts (user_id) VALUES ($1)")
        .bind(user.id)
        .execute(&mut *tx)
        .await?;
    // 3. The second factor.
    let st = factors::states(&mut tx, user.id).await?;
    let mut used = vec![FactorRef {
        factor: Factor::RecoveryCodes,
        generation: st.recovery_codes_generation,
    }];
    let mut oidc = false;
    let ok = match (&body.second, place) {
        (Some(StartFactor::Password { password }), Some(place)) => {
            let key = crate::ratelimit::account::CounterKey::password(&user.username);
            let reserved = crate::auth::login::reserve_password(ctx.redis, &key).await?;
            let hash = st.has_password.then(|| hash_now.clone()).flatten();
            let valid = match place.verify_account(password, hash.as_deref()).await {
                Ok(valid) => valid,
                Err(e) => {
                    // The check failed on the server: the try goes back, and
                    // the rollback keeps the code unused and the start uncounted.
                    let _ = crate::ratelimit::account::AccountLimiter::new(ctx.redis)
                        .give_back(&key, &reserved)
                        .await;
                    return Err(e.into());
                }
            };
            // B.5: reset only when `/auth/login` would answer this password
            // with a next step; anything else counts as a failure.
            let right = crate::auth::login::password_next_step(
                &mut tx,
                user.id,
                false,
                hash.as_deref(),
                valid,
            )
            .await?
            .is_some();
            if right {
                crate::auth::login::password_success(ctx.redis, &key, user.id).await;
            } else {
                failure_effects(state, &key, user.id, reserved);
            }
            used.push(FactorRef {
                factor: Factor::Password,
                generation: st.password.generation,
            });
            valid && st.password.state == FactorState::Active
        }
        (Some(StartFactor::Totp { code }), _) => match &secret_now {
            // Any state (B.1: a throttled or compromised TOTP still proves
            // possession for a delayed request); the replay store applies.
            Some(secret) => {
                let (valid, reserved) = crate::auth::totp_guard::check_reserved(
                    ctx,
                    user.id,
                    secret,
                    &user.username,
                    code.trim(),
                    st.totp.generation,
                )
                .await?;
                crate::auth::totp_guard::settle(
                    ctx,
                    Some(state),
                    user.id,
                    valid,
                    crate::auth::totp_guard::Used {
                        totp_generation: st.totp.generation,
                        password: None,
                    },
                    reserved,
                )
                .await;
                used.push(FactorRef {
                    factor: Factor::Totp,
                    generation: st.totp.generation,
                });
                valid
            }
            None => false,
        },
        (
            Some(StartFactor::Oidc {
                oidc_code,
                verifier,
            }),
            _,
        ) => {
            oidc = true;
            // A store error answers 503; the transaction is not committed,
            // so the recovery code stays unused and no start is counted.
            match redeem_oidc_code(ctx, oidc_code, verifier.as_deref()).await {
                Err(AuthError::ServiceUnavailable) => return Err(AuthError::ServiceUnavailable),
                Ok(f) if f.user_id == user.id => {
                    provider_still_signs_in(&mut tx, user.id, f.identity_id).await?
                }
                _ => false,
            }
        }
        _ => false,
    };
    if !ok {
        let left = crate::auth::recovery_codes::left_conn(&mut tx, user.id).await?;
        // The code stays consumed and the start counted.
        tx.commit().await?;
        return Err(AuthError::RequestFactorInvalid {
            recovery_codes_left: left,
        });
    }
    let lost_device_ids: Vec<Uuid> = if lost_all {
        sqlx::query_scalar(
            "SELECT id FROM approval_devices WHERE user_id = $1 AND state = 'active' ORDER BY id",
        )
        .bind(user.id)
        .fetch_all(&mut *tx)
        .await?
    } else {
        Vec::new()
    };
    let started = core::insert_tx(
        &mut tx,
        ctx,
        NewRequest {
            user_id: user.id,
            kind: RequestKind::SelfService,
            purpose: Purpose::Recovery,
            factors: used,
            oidc,
            lost_device_ids,
            started_by: None,
            started_by_device: None,
            enrollment_id: None,
            pending: None,
            with_secret: true,
        },
    );
    let started = match started.await {
        Ok(s) => s,
        Err(e @ (AuthError::AccountRequestOpen | AuthError::NoIndependentCanceller)) => {
            // The consumed code and the counted start stay.
            tx.commit().await?;
            return Err(e);
        }
        Err(e) => return Err(e),
    };
    tx.commit().await?;
    Ok(started)
}

/// The 20/100 effects of a failed password whose try was reserved (Task 26;
/// spawned: the caller holds the account lock).
fn failure_effects(
    state: &AppState,
    key: &crate::ratelimit::account::CounterKey,
    user: Uuid,
    failure: crate::ratelimit::account::Failure,
) {
    let state = state.clone();
    let key = key.clone();
    crate::shutdown::spawn_follow_up(async move {
        if let Err(e) = crate::auth::login::account_failure(&state, &key, Some(user), failure).await
        {
            tracing::warn!(error = %e, "password failure effects failed");
        }
    });
}

/// A sign-in counts as fresh this long after its `auth_time` (C27).
pub const OIDC_FRESH_SECS: i64 = 300;

/// The Valkey record behind a one-time request `oidc_code` (60 s).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RequestOidcGrant {
    /// `None`: a stale or unlinked sign-in (the code redeems to nothing).
    pub user_id: Option<Uuid>,
    /// The linked identity that signed in; without it the code redeems to
    /// nothing.
    pub identity_id: Option<Uuid>,
    pub auth_time: Option<DateTime<Utc>>,
    /// Native starts bind the code to this S256 challenge.
    pub client_challenge: Option<String>,
}

/// The Valkey key of a request `oidc_code` (only its hash is stored).
#[must_use]
pub fn request_code_key(code: &str) -> String {
    use sha2::Digest;
    format!(
        "oidc:request:{}",
        hex::encode(sha2::Sha256::digest(code.as_bytes()))
    )
}

/// Redeem a one-time request OIDC code (single use, also when it fails): a
/// native code needs the verifier of its `client_challenge`.
pub async fn redeem_oidc_code(
    ctx: &AuthCtx<'_>,
    code: &str,
    verifier: Option<&str>,
) -> AuthResult<OidcFactor> {
    use fred::interfaces::KeysInterface;
    let raw: Option<String> = ctx
        .redis
        .getdel(request_code_key(code))
        .await
        .map_err(|_| AuthError::ServiceUnavailable)?;
    let grant: RequestOidcGrant = raw
        .and_then(|r| serde_json::from_str(&r).ok())
        .ok_or(AuthError::InvalidCredentials)?;
    if let Some(challenge) = &grant.client_challenge {
        let ok =
            verifier.is_some_and(|v| crate::auth::oidc::client_challenge_matches(v, challenge));
        if !ok {
            return Err(AuthError::InvalidCredentials);
        }
    }
    match (grant.user_id, grant.identity_id, grant.auth_time) {
        // Codex r2: still fresh at redemption, not only at the callback.
        (Some(user_id), Some(identity_id), Some(auth_time))
            if (Utc::now() - auth_time).num_seconds() <= OIDC_FRESH_SECS =>
        {
            Ok(OidcFactor {
                user_id,
                identity_id,
                auth_time,
            })
        }
        _ => Err(AuthError::InvalidCredentials),
    }
}

/// Whether the account can still sign in with the identity `identity_id`:
/// provider sign-in is switched on and exactly this identity is still active.
/// Read under the account lock when a request starts with a provider code, so
/// a code from before an unlink starts nothing after it, also when another
/// identity of the provider was linked since. The switch and the provider
/// stay as they are until the request is written.
pub(super) async fn provider_still_signs_in(
    conn: &mut sqlx::PgConnection,
    user_id: Uuid,
    identity_id: Uuid,
) -> AuthResult<bool> {
    use crate::db;
    Ok(db::get_auth_methods_allowed_shared(conn).await?.oidc
        && db::identity_is_active(conn, user_id, identity_id).await?)
}

/// `POST /auth/account-requests/oidc/authorize/{provider_id}` body (native
/// starts; a browser sends none).
#[derive(Debug, Default, serde::Deserialize, utoipa::ToSchema)]
pub struct OidcRequestAuthorize {
    #[serde(default)]
    pub loopback_port: Option<u16>,
    #[serde(default)]
    pub callback_path: Option<String>,
    #[serde(default)]
    pub client_challenge: Option<String>,
}

/// Start a fresh OIDC sign-in as a request factor → `{url}` (browser,
/// Android) or `{url, flow_id}` (desktop, as its sign-in start; C29 step 8).
#[utoipa::path(
    post,
    path = "/auth/account-requests/oidc/authorize/{provider_id}",
    tag = "auth",
    params(("provider_id" = String, Path, description = "Provider slug")),
    request_body = OidcRequestAuthorize,
    responses((status = 200, description = "`{url}` or `{url, flow_id}`"), (status = 400, description = "OIDC_CLIENT_OUTDATED or VALIDATION_ERROR")),
)]
#[tracing::instrument(skip_all, fields(provider = %provider))]
pub async fn oidc_request_authorize(
    axum::extract::State(state): axum::extract::State<AppState>,
    axum::extract::Path(provider): axum::extract::Path<String>,
    headers: axum::http::HeaderMap,
    body: Option<axum::Json<OidcRequestAuthorize>>,
) -> AuthResult<axum::response::Response> {
    use crate::auth::client_class::ClientClass;
    use crate::auth::oidc::NativeLogin;
    let body = body.map(|b| b.0).unwrap_or_default();
    let native = match ClientClass::from_headers(&headers) {
        ClientClass::Web => {
            if body.client_challenge.is_some() || body.loopback_port.is_some() {
                return Err(AuthError::OidcClientOutdated);
            }
            None
        }
        ClientClass::Desktop => {
            let (Some(port), Some(path), Some(_)) = (
                body.loopback_port,
                body.callback_path.as_deref(),
                body.client_challenge.as_deref(),
            ) else {
                return Err(AuthError::OidcClientOutdated);
            };
            if port < 1024
                || path.len() != 43
                || crate::approvals::secrets::b64u_decode(path).is_none()
            {
                return Err(AuthError::Validation(
                    "loopback_port or callback_path".into(),
                ));
            }
            Some(NativeLogin::Desktop {
                flow_id: Uuid::new_v4(),
                loopback: crate::auth::passkeys::desktop_page::LoopbackTarget {
                    port,
                    callback_path: path.to_string(),
                },
            })
        }
        ClientClass::Android => {
            if body.client_challenge.is_none() {
                return Err(AuthError::OidcClientOutdated);
            }
            Some(NativeLogin::Android)
        }
    };
    crate::auth::login::start_oidc_flow_with(
        &state,
        &provider,
        None,
        body.client_challenge.as_deref(),
        crate::auth::oidc::OidcFlowPurpose::RequestFactor,
        true,
        native,
    )
    .await
}
