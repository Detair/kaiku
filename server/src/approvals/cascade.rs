//! B.7 rule 2: invalidation cascades, each in the transaction of its cause.
//!
//! - ending a session voids its step-up grants and the enrolments it issued (Tasks 9 and 11 fill
//!   [`on_sessions_ended`]) and deletes its push subscriptions (not a key phone's);
//! - revoking an authenticator ends its sessions and voids its open challenges, the grants it
//!   produced and the enrolments it issued ([`on_authenticator_revoked`]; L1b adds requests); a key
//!   device also ends the sessions it confirmed (QR, password or OIDC + phone confirmation) and the
//!   sessions whose confirming device is unknown (from before the approver was recorded);
//! - ending a factor generation ends the sessions that signed in with it, then expires the login
//!   attempts and voids the account requests that used it ([`on_generation_ended`]);
//! - unlinking a sign-in provider ends the sessions that signed in through one, expires the
//!   account's open `oidc` login attempts and voids its open account requests that used one
//!   ([`on_provider_unlinked`]).
//!
//! Lock order (B.7): the callers hold the account lock; then sessions (rows ended here), then
//! grants and enrolments (the session cascade), then challenges, attempts and requests. Every
//! other path that writes these sessions either holds the same account lock (sign-in, collect,
//! the other revocations and factor changes, a logout) or touches a single session row and nothing
//! that is locked here before sessions (refresh).
//!
//! The session cascade deliberately leaves challenges alone: a `device_stepup` challenge is
//! answerable only from its requesting session (re-read live under the account lock), and an
//! `enroll`/`enroll_pop` effect re-checks its enrolment's state under the lock. Paths that end
//! sessions without the account lock (refresh) therefore never lock challenge rows.

use sqlx::PgConnection;
use uuid::Uuid;

use crate::auth::ctx::AuthCtx;
use crate::auth::revocation::{end_sessions_tx, EndReason};
use crate::auth::strong::AuthenticatorRef;
use crate::auth::AuthResult;

/// What a revocation cascade voided (later tasks add their objects).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CascadeOutcome {
    pub ended_sessions: Vec<Uuid>,
    /// A revoked authenticator: what its removal notice names (what was
    /// added or set through it; `added_by::named_by_removal`). Nothing of it
    /// is revoked or changed.
    pub named: crate::auth::added_by::Named,
}

/// The cascade of an ended factor generation (B.7 rule 2).
///
/// A password, TOTP secret or recovery-code set was replaced, removed or
/// marked compromised: every live session of the user that signed in with
/// that password or TOTP generation ends (`factor_ended`), except `keep`
/// (the acting session of the owner rule's part 2, which has just proved a
/// fresh factor); then login attempts (Task 17) and account requests
/// (Task 21) that used `used` end.
#[tracing::instrument(skip(conn, ctx))]
pub async fn on_generation_ended(
    conn: &mut PgConnection,
    ctx: &AuthCtx<'_>,
    user_id: Uuid,
    used: crate::auth::factors::FactorRef,
    keep: Option<Uuid>,
) -> AuthResult<CascadeOutcome> {
    use crate::auth::factors::Factor;
    let sql = match used.factor {
        Factor::Password => Some(
            "SELECT id FROM sessions
              WHERE user_id = $1 AND ended_at IS NULL AND password_generation = $2
                AND ($3::uuid IS NULL OR id <> $3)",
        ),
        Factor::Totp => Some(
            "SELECT id FROM sessions
              WHERE user_id = $1 AND ended_at IS NULL AND totp_generation = $2
                AND ($3::uuid IS NULL OR id <> $3)",
        ),
        // Recovery codes never sign in.
        Factor::RecoveryCodes => None,
    };
    let ended_sessions = match sql {
        Some(sql) => {
            let sids: Vec<Uuid> = sqlx::query_scalar(sql)
                .bind(user_id)
                .bind(used.generation)
                .bind(keep)
                .fetch_all(&mut *conn)
                .await?;
            end_sessions_tx(conn, ctx, user_id, &sids, EndReason::FactorEnded).await?
        }
        None => Vec::new(),
    };
    crate::auth::login_attempts::core::on_generation_ended(conn, user_id, used).await?;
    crate::auth::account_requests::core::on_generation_ended(conn, ctx, user_id, used).await?;
    Ok(CascadeOutcome {
        ended_sessions,
        named: crate::auth::added_by::Named::default(),
    })
}

/// B.7 rule 2: the account unlinked a sign-in provider.
///
/// Every live session that signed in through a provider ends
/// (`factor_ended`; a session does not record which provider, so with two
/// linked ones it ends for either), its open `oidc` login attempts expire
/// and its open account requests with an `oidc` factor are void (they record
/// no provider either). Returns the ended sessions. The caller holds the
/// account lock.
#[tracing::instrument(skip(conn, ctx))]
pub async fn on_provider_unlinked(
    conn: &mut PgConnection,
    ctx: &AuthCtx<'_>,
    user_id: Uuid,
) -> AuthResult<Vec<Uuid>> {
    let sids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM sessions
          WHERE user_id = $1 AND ended_at IS NULL AND 'oidc' = ANY(auth_methods)",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    let ended = end_sessions_tx(conn, ctx, user_id, &sids, EndReason::FactorEnded).await?;
    crate::auth::login_attempts::core::on_provider_unlinked(conn, user_id).await?;
    crate::auth::account_requests::core::on_provider_unlinked(conn, ctx, user_id).await?;
    Ok(ended)
}

/// B.7 rule 2: the account's recovery contact changed or was removed; open
/// requests that recorded the old contact lose that route (Task 21).
#[tracing::instrument(skip_all)]
pub async fn on_contact_changed(
    conn: &mut PgConnection,
    ctx: &AuthCtx<'_>,
    account: Uuid,
) -> AuthResult<()> {
    crate::auth::account_requests::core::recheck_routes(conn, ctx, None, Some(account)).await
}

/// The cascade of ended sessions (called by `end_sessions_tx`).
///
/// Their grants, the enrolments they issued and their push subscriptions go
/// (a key phone's row stays with its device; see
/// [`crate::push::delete_for_ended_sessions`]).
pub async fn on_sessions_ended(
    conn: &mut PgConnection,
    _ctx: &AuthCtx<'_>,
    sids: &[Uuid],
    reason: EndReason,
) -> AuthResult<()> {
    if sids.is_empty() {
        return Ok(());
    }
    crate::auth::step_up::void_for_sessions(conn, sids).await?;
    super::enrollments::expire_for_sessions(conn, sids).await?;
    crate::push::delete_for_ended_sessions(conn, sids, reason.leaves_device_rows_to_revocation())
        .await?;
    Ok(())
}

/// The cascade of a revoked authenticator of `user_id`.
///
/// Every live session it created (or that is its own device session) ends
/// with `authenticator_revoked`. A key device also ends every live session it
/// confirmed (`approved_by_id`) and, if it had ever been active
/// (`activated_at` set), every live session confirmed by an unknown key
/// device of the account (`approved_by_type` set, id `NULL`: sessions from
/// before the approver was recorded), whatever the reason of the
/// revocation. A device that was only ever pending confirmed nothing. The
/// outcome carries what the removal notice names (`named`): the
/// still-active authenticators added through it and what its step-up set;
/// none of them is revoked here.
#[tracing::instrument(skip(conn, ctx))]
pub async fn on_authenticator_revoked(
    conn: &mut PgConnection,
    ctx: &AuthCtx<'_>,
    user_id: Uuid,
    a: AuthenticatorRef,
) -> AuthResult<CascadeOutcome> {
    let ended_sessions = end_for_revoked(conn, ctx, user_id, a).await?;
    // Named in the removal notice only; their state does not change.
    let named = crate::auth::added_by::named_by_removal(conn, user_id, a).await?;
    Ok(CascadeOutcome {
        ended_sessions,
        named,
    })
}

/// [`on_authenticator_revoked`] without working out what a removal notice
/// would name: for a revocation that records no notice (the passkey domain
/// changed). Returns the ended sessions.
#[tracing::instrument(skip(conn, ctx))]
pub async fn end_for_revoked(
    conn: &mut PgConnection,
    ctx: &AuthCtx<'_>,
    user_id: Uuid,
    a: AuthenticatorRef,
) -> AuthResult<Vec<Uuid>> {
    let sids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM sessions
          WHERE user_id = $1 AND ended_at IS NULL
            AND ((authenticator_type = $2 AND authenticator_id = $3)
                 OR ($2 = 'key_device' AND approved_by_type = 'key_device'
                     AND (approved_by_id = $3
                          OR (approved_by_id IS NULL
                              AND EXISTS (SELECT 1 FROM approval_devices d
                                           WHERE d.id = $3 AND d.activated_at IS NOT NULL)))))",
    )
    .bind(user_id)
    .bind(a.as_str())
    .bind(a.id)
    .fetch_all(&mut *conn)
    .await?;
    let ended_sessions =
        end_sessions_tx(conn, ctx, user_id, &sids, EndReason::AuthenticatorRevoked).await?;
    crate::auth::step_up::void_for_authenticator(conn, a).await?;
    if a.kind == crate::auth::strong::AuthenticatorKind::KeyDevice {
        super::enrollments::expire_for_device(conn, a.id).await?;
        // Its open challenges (they name the device by its install id).
        let install: Option<Uuid> =
            sqlx::query_scalar("SELECT device_id FROM approval_devices WHERE id = $1")
                .bind(a.id)
                .fetch_optional(&mut *conn)
                .await?;
        if let Some(install) = install {
            super::core::void_for_device(conn, user_id, install).await?;
        }
    }
    crate::auth::account_requests::core::on_authenticator_revoked(conn, ctx, user_id, a).await?;
    Ok(ended_sessions)
}
