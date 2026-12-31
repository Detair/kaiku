//! Linked-identity management handlers.
//!
//! Lets an authenticated user view the external (OIDC) identities linked to
//! their account, start a flow to link an additional one, and unlink an
//! existing one. The link flow itself reuses the OIDC machinery in
//! [`super::login`]; the callback distinguishes a link from a login by the
//! `OidcFlowPurpose::Link` carried in the encrypted flow state. The callback
//! links nothing: it hands back a one-time code, and [`link_complete`] links
//! the identity for the session that started the flow.
//!
//! A system admin may link only from an elevated session (C24): otherwise a
//! stolen, non-elevated admin token could link an attacker-controlled
//! identity, sign in through it and elevate from that new session.

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use axum::Json;
use uuid::Uuid;

use super::ctx::AuthCtx;
use super::error::{AuthError, AuthResult};
use super::login::start_oidc_flow;
use super::middleware::AuthUser;
use super::oidc::{link_key, OidcFlowPurpose, OidcLinkGrant, OIDC_LINK_TTL_SECS};
use super::step_up::{self, StepUpAction, StepUpTarget};
use super::types::{IdentityInfo, IdentityListResponse, LinkIdentityRequest, OidcAuthorizeQuery};
use crate::api::AppState;
use crate::db;

/// List the external identities linked to the authenticated account.
///
/// GET /auth/me/identities
#[utoipa::path(
    get,
    path = "/auth/me/identities",
    tag = "auth",
    responses(
        (status = 200, description = "Linked external identities", body = IdentityListResponse),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state))]
pub async fn list_identities(
    State(state): State<AppState>,
    auth_user: AuthUser,
) -> AuthResult<Json<IdentityListResponse>> {
    let identities = db::list_user_identities(&state.db, auth_user.id).await?;

    // The enabled providers: their names (the slug stands in for one that is
    // gone or switched off) and the issuer an identity must have to sign in.
    let providers: HashMap<String, db::OidcProviderRow> = db::list_oidc_providers(&state.db)
        .await?
        .into_iter()
        .map(|p| (p.slug.clone(), p))
        .collect();

    let infos = identities
        .into_iter()
        .map(|i| {
            let provider = providers.get(&i.provider_slug);
            IdentityInfo {
                provider_name: provider
                    .map_or_else(|| i.provider_slug.clone(), |p| p.display_name.clone()),
                active: provider.is_some_and(|p| i.issuer == Some(p.identity_issuer())),
                id: i.id,
                provider_slug: i.provider_slug,
                email: i.email,
                created_at: i.created_at,
                last_used_at: i.last_used_at,
            }
        })
        .collect();

    Ok(Json(IdentityListResponse { identities: infos }))
}

/// Begin linking an additional external identity to the authenticated account.
///
/// GET /auth/me/identities/authorize/{provider}
#[utoipa::path(
    get,
    path = "/auth/me/identities/authorize/{provider}",
    tag = "auth",
    params(
        ("provider" = String, Path, description = "OIDC provider slug"),
        ("redirect_uri" = Option<String>, Query, description = "Optional localhost redirect (Tauri)"),
    ),
    responses(
        (status = 307, description = "Redirect to provider authorization URL"),
        (status = 400, description = "OIDC not configured or auth method disabled"),
        (status = 403, description = "A system admin must use an elevated session (`ELEVATION_REQUIRED`)"),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state, query), fields(provider = %provider))]
pub async fn link_authorize(
    State(state): State<AppState>,
    auth_user: AuthUser,
    Path(provider): Path<String>,
    axum::extract::Query(query): axum::extract::Query<OidcAuthorizeQuery>,
) -> Result<Response, AuthError> {
    // C27: a full session and the step-up `identity.link`, consumed when
    // the flow starts (an OIDC identity is a sign-in method, B.1).
    super::guards::require_full(&auth_user)?;
    if !admin_may_link(&state, auth_user.id, auth_user.session_id).await? {
        return Err(AuthError::ElevationRequired);
    }
    let mut tx = state.db.begin().await?;
    crate::approvals::transition::lock_accounts(&mut tx, &[auth_user.id]).await?;
    let grant = step_up::consume_tx(
        &mut tx,
        &auth_user,
        StepUpAction::IdentityLink,
        &StepUpTarget::None,
    )
    .await?;
    let event = step_up::record_action_tx(
        &mut tx,
        &auth_user,
        &grant,
        StepUpAction::IdentityLink,
        &provider,
    )
    .await?;
    // The grant is spent before the provider round trip (no transaction is
    // held across it); a failed start needs a new step-up.
    tx.commit().await?;
    crate::security_events::spawn_delivery(&state, vec![event]);
    let want_json = query.response.as_deref() == Some("json");
    start_oidc_flow(
        &state,
        &provider,
        query.redirect_uri.as_deref(),
        None,
        OidcFlowPurpose::Link {
            user_id: auth_user.id,
            session_id: auth_user.session_id,
        },
        want_json,
    )
    .await
}

/// Finish linking: redeem the one-time code the provider callback handed back.
///
/// POST /auth/me/identities/link
///
/// Any try consumes the code. Only the session that started the link can
/// redeem it, while it is live and full, the account is not banned and a
/// system admin is still elevated. An identity that is already linked to
/// this account is a success.
#[utoipa::path(
    post,
    path = "/auth/me/identities/link",
    tag = "auth",
    request_body = LinkIdentityRequest,
    responses(
        (status = 204, description = "Identity linked (or already linked to this account)"),
        (status = 400, description = "Unknown, expired, used or foreign code (`OIDC_LINK_INVALID`)"),
        (status = 403, description = "`FULL_SESSION_REQUIRED`, `ACCOUNT_BANNED`, `ELEVATION_REQUIRED` (a system admin needs an elevated session) or `AUTH_METHOD_DISABLED`"),
        (status = 409, description = "Linked elsewhere, or the account already has an identity of the provider (`IDENTITY_ALREADY_LINKED`)"),
        (status = 503, description = "Valkey unavailable (`SERVICE_UNAVAILABLE`)"),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip_all, fields(user_id = %auth_user.id))]
pub async fn link_complete(
    State(state): State<AppState>,
    auth_user: AuthUser,
    Json(body): Json<LinkIdentityRequest>,
) -> AuthResult<StatusCode> {
    use fred::interfaces::KeysInterface;
    if body.code.is_empty() || body.code.len() > 128 {
        return Err(AuthError::OidcLinkInvalid);
    }
    let raw: Option<String> = state
        .redis
        .getdel(link_key(&body.code))
        .await
        .map_err(|e| {
            tracing::error!(error = %e, "Failed to read the identity link code");
            AuthError::ServiceUnavailable
        })?;
    let grant: OidcLinkGrant = raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .ok_or(AuthError::OidcLinkInvalid)?;
    let age = chrono::Utc::now().timestamp() - grant.created_at;
    if !(0..=OIDC_LINK_TTL_SECS).contains(&age)
        || grant.user_id != auth_user.id
        || auth_user.session_id != Some(grant.session_id)
    {
        tracing::info!(provider = %grant.slug, "identity link code refused (expired or another session)");
        return Err(AuthError::OidcLinkInvalid);
    }

    // The account lock, then the session row, then the switch and the
    // provider (shared): an end of the session, a ban, an unlink or a change
    // by an admin commits either before this (and is seen) or after it. All
    // that decides is read after the locks.
    let mut tx = state.db.begin().await?;
    let locked = crate::approvals::transition::lock_accounts(&mut tx, &[auth_user.id]).await?;
    let sid = step_up::lock_full_session(&mut tx, &auth_user).await?;
    let account = locked.get(&auth_user.id).ok_or(AuthError::InvalidToken)?;
    if account.banned {
        return Err(AuthError::AccountBanned);
    }
    if !db::get_auth_methods_allowed_shared(&mut tx).await?.oidc {
        return Err(AuthError::AuthMethodDisabled);
    }
    // The identity belongs to its issuer: a provider changed since the
    // callback proves nothing about it.
    let current = db::find_enabled_oidc_provider_shared(&mut tx, &grant.slug).await?;
    if current.is_none_or(|provider| provider.identity_issuer() != grant.issuer) {
        tracing::info!(provider = %grant.slug, "identity link code refused (provider changed)");
        return Err(AuthError::OidcLinkInvalid);
    }
    let elevated = crate::admin::queries::has_active_elevated_session(&mut *tx, auth_user.id, sid)
        .await
        .map_err(|e| AuthError::Internal(format!("Elevation lookup failed: {e}")))?;
    if account.is_admin && !elevated {
        return Err(AuthError::ElevationRequired);
    }
    match db::find_linked_identity(&mut *tx, &grant.slug, &grant.issuer, &grant.subject).await? {
        Some(linked) if linked.user_id == auth_user.id => {
            tracing::info!(provider = %grant.slug, "OIDC identity already linked to this account");
            return Ok(StatusCode::NO_CONTENT);
        }
        Some(_) => return Err(AuthError::IdentityAlreadyLinked),
        None => {}
    }
    let identity = match db::insert_user_identity(
        &mut *tx,
        auth_user.id,
        &grant.slug,
        &grant.issuer,
        &grant.subject,
        grant.email.as_deref(),
    )
    .await
    {
        Ok(identity) => identity,
        // Another account linked it at the same time, or this account
        // already has an identity of the provider.
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return Err(AuthError::IdentityAlreadyLinked);
        }
        Err(e) => return Err(e.into()),
    };
    // Linked from an elevated session: may confirm re-authentication right
    // away (C24); otherwise only sessions started later can.
    if elevated {
        sqlx::query("UPDATE user_identities SET linked_while_elevated = TRUE WHERE id = $1")
            .bind(identity.id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    tracing::info!(provider = %grant.slug, "Linked OIDC identity to account");
    Ok(StatusCode::NO_CONTENT)
}

/// Generic hand-back code: the session that started the link flow has ended
/// (missing, expired or revoked), or the flow state names no session.
pub(super) const LINK_SESSION_INVALID: &str = "LINK_SESSION_INVALID";
/// Hand-back code for a system admin linking from a non-elevated session
/// (same code as the admin middleware's 403).
pub(super) const ELEVATION_REQUIRED: &str = "ELEVATION_REQUIRED";
/// Hand-back code for a banned account.
pub(super) const ACCOUNT_BANNED: &str = "ACCOUNT_BANNED";

/// Whether `user_id` may link an identity from `session_id`: always for a
/// non-admin; a system admin only from an unexpired elevated session.
pub(super) async fn admin_may_link(
    state: &AppState,
    user_id: Uuid,
    session_id: Option<Uuid>,
) -> AuthResult<bool> {
    if crate::permissions::queries::get_system_admin(&state.db, user_id)
        .await?
        .is_none()
    {
        return Ok(true);
    }
    let Some(session_id) = session_id else {
        return Ok(false);
    };
    crate::admin::queries::has_active_elevated_session(&state.db, user_id, session_id)
        .await
        .map_err(|e| AuthError::Internal(format!("Elevation lookup failed: {e}")))
}

/// Re-check, in the link callback, the session that started the flow:
/// `Some(code)` refuses the link with that hand-back code.
///
/// Refused when the state names no session (legacy `link_user_id` states),
/// the session is missing, ended, expired or denylisted, the account is
/// banned, or a system admin's session is no longer elevated. The committed
/// session row decides; an unreadable denylist is skipped (B.4 rev 5).
pub(super) async fn link_refusal(
    state: &AppState,
    user_id: Uuid,
    session_id: Option<Uuid>,
) -> AuthResult<Option<&'static str>> {
    let Some(sid) = session_id else {
        return Ok(Some(LINK_SESSION_INVALID));
    };
    let live = crate::admin::queries::is_active_session(&state.db, user_id, sid)
        .await
        .map_err(|e| AuthError::Internal(format!("Session lookup failed: {e}")))?;
    if !live {
        return Ok(Some(LINK_SESSION_INVALID));
    }
    // The committed row above decides; a denylist hit only rejects
    // earlier, and an unreachable denylist is skipped (B.4 rev 5).
    if super::session_check::denylist(&state.redis, sid).await
        == super::session_check::Denylist::Hit
    {
        return Ok(Some(LINK_SESSION_INVALID));
    }
    if super::queries::is_user_globally_banned(&state.db, user_id).await? {
        return Ok(Some(ACCOUNT_BANNED));
    }
    if !admin_may_link(state, user_id, Some(sid)).await? {
        return Ok(Some(ELEVATION_REQUIRED));
    }
    Ok(None)
}

/// Unlink an external identity from the authenticated account.
///
/// Ends the account's sessions that signed in through a provider, its open
/// provider sign-ins and its open account requests that used one as a factor.
///
/// `DELETE /auth/me/identities/{id}`
#[utoipa::path(
    delete,
    path = "/auth/me/identities/{id}",
    tag = "auth",
    params(("id" = Uuid, Path, description = "Identity ID to unlink")),
    responses(
        (status = 204, description = "Identity unlinked"),
        (status = 404, description = "Identity not found or not owned by the caller"),
        (status = 409, description = "Cannot remove the account's only login method"),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state))]
pub async fn unlink_identity(
    State(state): State<AppState>,
    auth_user: AuthUser,
    Path(identity_id): Path<Uuid>,
) -> AuthResult<StatusCode> {
    // C27: a full session and the step-up `identity.unlink`/id. Ownership,
    // the last-sign-in-method guard, the grant and the delete run in one
    // transaction under the account lock. Ownership failure is a 404 so
    // other accounts' identity ids cannot be probed.
    super::guards::require_full(&auth_user)?;
    let target = StepUpTarget::Id(identity_id);
    let mut tx = state.db.begin().await?;
    crate::approvals::transition::lock_accounts(&mut tx, &[auth_user.id]).await?;
    let label =
        step_up::target_label_tx(&mut tx, auth_user.id, StepUpAction::IdentityUnlink, &target)
            .await?;
    match db::unlink_identity_tx(&mut tx, auth_user.id, identity_id).await? {
        db::UnlinkOutcome::Deleted => {
            let grant =
                step_up::consume_tx(&mut tx, &auth_user, StepUpAction::IdentityUnlink, &target)
                    .await?;
            // What signed in through the provider ends with the link. The
            // acting session is full, so it never did.
            let ended = crate::approvals::cascade::on_provider_unlinked(
                &mut tx,
                &AuthCtx::from(&state),
                auth_user.id,
            )
            .await?;
            let event = step_up::record_action_ending_tx(
                &mut tx,
                &auth_user,
                &grant,
                StepUpAction::IdentityUnlink,
                &label,
                Some(ended.len()),
            )
            .await?;
            tx.commit().await?;
            crate::security_events::spawn_delivery(&state, vec![event]);
            tracing::info!(user_id = %auth_user.id, identity_id = %identity_id, ended_sessions = ended.len(), "Unlinked OIDC identity");
            Ok(StatusCode::NO_CONTENT)
        }
        db::UnlinkOutcome::NotFound => {
            // The grant check comes first for an existing identity only, so
            // an unknown id answers the same with or without a grant.
            Err(AuthError::NotFound("Identity not found".to_string()))
        }
        db::UnlinkOutcome::WouldLockOut => Err(AuthError::CannotUnlinkLastIdentity),
    }
}
