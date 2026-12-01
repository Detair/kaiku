//! "That wasn't me" (B.2 repudiation table; C28).
//!
//! The owner reports an event under the owner action rule: part 1 (a full
//! session and an `event.repudiate` grant made by a strong authenticator
//! older than the event and not its subject) or part 2 (no active strong
//! authenticator, a session older than the event and a fresh factor; part 2
//! never revokes). Effects run in one transaction under the account lock.

use axum::extract::{Path, State};
use axum::Json;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use uuid::Uuid;

use super::ctx::AuthCtx;
use super::error::{AuthError, AuthResult};
use super::factors::{self, Factor, FactorRef, StateCause};
use super::owner_rule::{authorize, OwnerAuthority, OwnerTarget};
use super::revocation::{end_sessions_tx, EndReason};
use super::step_up::{StepUpAction, StepUpTarget};
use super::strong::{AuthenticatorKind, AuthenticatorRef};
use super::AuthUser;
use crate::api::AppState;
use crate::security_events::queries::EventRow;
use crate::security_events::{record, spawn_delivery, Actor, EventType, NewSecurityEvent};

/// Event types "That wasn't me" applies to.
pub const REPUDIABLE: &[&str] = &[
    "sign_in",
    "sign_in_not_finished",
    "step_up_action",
    "authenticator_added",
    "password_set",
    "password_changed",
];

/// What a repudiation did.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RepudiationOutcome {
    pub event: crate::security_events::SecurityEvent,
    /// Every session the report ended: the reported sign-in's, and those
    /// ended with a revoked authenticator or a blocked factor.
    pub ended_session_ids: Vec<Uuid>,
    pub revoked_authenticator_ids: Vec<Uuid>,
    /// `password` and/or `totp`.
    pub compromised: Vec<String>,
    pub voided_request_ids: Vec<Uuid>,
}

/// The effects of repudiating `ev` (B.2): which session ends, which
/// authenticator is revoked, which factor generations are compromised.
pub struct Effects {
    pub session: Option<Uuid>,
    pub revoke: Option<AuthenticatorRef>,
    pub compromise: Vec<FactorRef>,
}

fn authenticator_of(ev: &EventRow) -> Option<AuthenticatorRef> {
    let kind = AuthenticatorKind::parse(ev.authenticator_type.as_deref()?)?;
    Some(AuthenticatorRef {
        kind,
        id: ev.authenticator_id?,
    })
}

fn methods_of(details: &serde_json::Value) -> Vec<String> {
    details["auth_methods"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|m| m.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// The factor generation an event made (`details.generation`), if recorded.
fn made(ev: &EventRow, factor: Factor) -> Option<FactorRef> {
    ev.details["generation"]
        .as_i64()
        .map(|generation| FactorRef { factor, generation })
}

/// The `{factor, generation}` list a sign-in event recorded.
fn recorded_factors(ev: &EventRow) -> Vec<FactorRef> {
    ev.details["factors"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|f| {
                    let factor = match f["factor"].as_str()? {
                        "password" => Factor::Password,
                        "totp" => Factor::Totp,
                        _ => return None,
                    };
                    Some(FactorRef {
                        factor,
                        generation: f["generation"].as_i64()?,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The authenticator a report of this event would revoke: a passkey or key
/// device that *signed in* (one that only approved a relayed QR is not), or
/// one that was added (never for a TOTP addition).
fn revoke_target(
    event_type: &str,
    details: &serde_json::Value,
    authenticator: Option<AuthenticatorRef>,
) -> Option<AuthenticatorRef> {
    match event_type {
        "sign_in"
            if methods_of(details)
                .iter()
                .any(|x| x == "passkey" || x == "device_key") =>
        {
            authenticator
        }
        "authenticator_added" if details["type"].as_str() != Some("totp") => authenticator,
        _ => None,
    }
}

/// Decide the effects of `ev` (part 2 never revokes).
pub async fn effects(
    conn: &mut PgConnection,
    ev: &EventRow,
    may_revoke: bool,
) -> AuthResult<Effects> {
    let _ = conn;
    let mut out = Effects {
        session: None,
        revoke: None,
        compromise: Vec::new(),
    };
    match ev.event_type.as_str() {
        "sign_in" => {
            out.session = ev.session_id;
            if may_revoke {
                out.revoke = revoke_target(&ev.event_type, &ev.details, authenticator_of(ev));
            }
            // Exactly the generations the sign-in recorded; nothing for a
            // factor it did not record (mark_compromised_tx skips one
            // replaced since).
            out.compromise.extend(recorded_factors(ev));
        }
        // "Someone entered your password but did not finish": the password
        // generation it recorded (F3 step 6); nothing to end or revoke.
        "sign_in_not_finished" => out.compromise.extend(recorded_factors(ev)),
        // A step-up action: the session that made it ends; the authenticator
        // that only authorised it is never revoked (B.2 rev 4).
        "step_up_action" => out.session = ev.session_id,
        // The generation the event made, never the current one (B.7 rule 2).
        "authenticator_added" => match ev.details["type"].as_str() {
            Some("totp") => out.compromise.extend(made(ev, Factor::Totp)),
            _ if may_revoke => {
                out.revoke = revoke_target(&ev.event_type, &ev.details, authenticator_of(ev));
            }
            _ => {}
        },
        "password_set" | "password_changed" => out.compromise.extend(made(ev, Factor::Password)),
        _ => return Err(AuthError::RepudiateNotAllowed),
    }
    Ok(out)
}

async fn event_row(
    conn: &mut PgConnection,
    id: Uuid,
    lock: bool,
) -> sqlx::Result<Option<EventRow>> {
    let sql = if lock {
        concat!(
            "SELECT ",
            crate::event_columns!(),
            " FROM security_events e LEFT JOIN users a ON a.id = e.actor_user_id
              WHERE e.id = $1 FOR UPDATE OF e"
        )
    } else {
        concat!(
            "SELECT ",
            crate::event_columns!(),
            " FROM security_events e LEFT JOIN users a ON a.id = e.actor_user_id
              WHERE e.id = $1"
        )
    };
    sqlx::query_as(sql)
        .bind(id)
        .fetch_optional(&mut *conn)
        .await
}

/// Repudiate `event_id` as `by` (the caller holds the subject's lock and
/// decided `by` in the same transaction).
pub async fn repudiate_tx(
    conn: &mut PgConnection,
    ctx: &AuthCtx<'_>,
    event_id: Uuid,
    by: &OwnerAuthority,
) -> AuthResult<(RepudiationOutcome, Vec<Uuid>)> {
    let ev = event_row(conn, event_id, true)
        .await?
        .ok_or_else(|| AuthError::NotFound("event".into()))?;
    if ev.repudiated_at.is_some() {
        return Err(AuthError::EventAlreadyRepudiated);
    }
    let may_revoke = !matches!(by, OwnerAuthority::Part2 { .. });
    let fx = effects(conn, &ev, may_revoke).await?;
    // A newly added authenticator does not have an older one revoked: the
    // whole report is refused before anything is written (the caller rolls
    // back, so the grant stays). Ending sessions and marking factors alone
    // stay allowed.
    if let (OwnerAuthority::Part1 { grant }, Some(a)) = (by, fx.revoke) {
        if super::strong::is_live(conn, a).await? {
            super::strong::ensure_settled(
                conn,
                ev.subject_id,
                grant.by,
                Some(a),
                ctx.config.account_request_delay_hours,
            )
            .await?;
        }
    }
    let open_before: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM account_requests WHERE user_id = $1 AND state IN ('waiting', 'ready')",
    )
    .bind(ev.subject_id)
    .fetch_all(&mut *conn)
    .await?;
    // The answer names every session this report ends, also through the
    // authenticator and factor cascades: the subject's live sessions now,
    // compared after the effects.
    let live_before: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM sessions WHERE user_id = $1 AND ended_at IS NULL")
            .bind(ev.subject_id)
            .fetch_all(&mut *conn)
            .await?;
    let mut events = Vec::new();
    let mut ended = match fx.session {
        Some(sid) => {
            end_sessions_tx(conn, ctx, ev.subject_id, &[sid], EndReason::Repudiated).await?
        }
        None => Vec::new(),
    };
    let mut revoked = Vec::new();
    if let Some(a) = fx.revoke {
        let done = match a.kind {
            AuthenticatorKind::KeyDevice => {
                match crate::approvals::devices::revoke_tx(
                    conn,
                    ctx,
                    a.id,
                    crate::approvals::devices::RevokeReason::Repudiated,
                    Actor::User(ev.subject_id),
                )
                .await
                {
                    Ok((_, ids)) => {
                        events.extend(ids);
                        true
                    }
                    Err(crate::approvals::error::ApprovalError::KeyDeviceRevoked) => false,
                    Err(crate::approvals::error::ApprovalError::Auth(e)) => return Err(e),
                    Err(crate::approvals::error::ApprovalError::Database(e)) => {
                        return Err(AuthError::Database(e))
                    }
                    Err(e) => return Err(AuthError::Internal(e.to_string())),
                }
            }
            AuthenticatorKind::Passkey => {
                let n = sqlx::query(
                    // `ready_at` goes with `pending` (passkeys CHECK).
                    "UPDATE passkeys SET state = 'revoked', revoked_at = NOW(),
                            revoke_reason = 'repudiated', ready_at = NULL
                      WHERE id = $1 AND user_id = $2 AND state <> 'revoked'",
                )
                .bind(a.id)
                .bind(ev.subject_id)
                .execute(&mut *conn)
                .await?
                .rows_affected();
                if n > 0 {
                    let outcome = crate::approvals::cascade::on_authenticator_revoked(
                        conn,
                        ctx,
                        ev.subject_id,
                        a,
                    )
                    .await?;
                    let mut details = serde_json::json!({"type": "passkey", "by": "repudiated"});
                    // What was added or set through it is named, never revoked.
                    outcome.named.add_to(&mut details);
                    let mut removed = NewSecurityEvent::new(
                        ev.subject_id,
                        EventType::AuthenticatorRemoved,
                        Actor::User(ev.subject_id),
                        details,
                    );
                    removed.authenticator = Some(a);
                    events.push(record(conn, removed).await?);
                }
                n > 0
            }
        };
        if done {
            revoked.push(a.id);
        }
    }
    let mut compromised = Vec::new();
    // The sessions that signed in with these generations end; the acting
    // part-2 session stays only when it proved a recovery code.
    let keep = by.keep_session();
    for f in fx.compromise {
        if factors::mark_compromised_except_tx(
            conn,
            ctx,
            ev.subject_id,
            f,
            StateCause::Repudiation,
            Actor::User(ev.subject_id),
            keep,
        )
        .await?
        {
            compromised.push(f.factor.as_str().to_string());
        }
    }
    // Every session end in this transaction writes its `NOW()`; a session
    // that another request ended meanwhile carries that request's time.
    let cascaded: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM sessions WHERE id = ANY($1) AND ended_at = NOW() ORDER BY id",
    )
    .bind(&live_before)
    .fetch_all(&mut *conn)
    .await?;
    for sid in cascaded {
        if !ended.contains(&sid) {
            ended.push(sid);
        }
    }
    // The start of this transaction: an event whose `delivered_at` (stamped
    // in its delivery just before that commits) is later still gets its
    // follow-up push; one stamped earlier does not, even if its delivery
    // commits a moment after this report began.
    sqlx::query("UPDATE security_events SET repudiated_at = NOW() WHERE id = $1")
        .bind(ev.id)
        .execute(&mut *conn)
        .await?;
    let mut rec = NewSecurityEvent::new(
        ev.subject_id,
        EventType::Repudiated,
        Actor::User(ev.subject_id),
        serde_json::json!({
            "event_id": ev.id,
            "event_type": ev.event_type,
            "via": by.kind(),
        }),
    );
    rec.session_id = ev.session_id;
    events.push(record(conn, rec).await?);
    let voided: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM account_requests WHERE id = ANY($1) AND state = 'void'")
            .bind(&open_before)
            .fetch_all(&mut *conn)
            .await?;
    let fresh = event_row(conn, ev.id, false)
        .await?
        .ok_or_else(|| AuthError::NotFound("event".into()))?;
    let label = crate::security_events::notices::authenticator_label(conn, &fresh).await?;
    Ok((
        RepudiationOutcome {
            event: fresh.to_wire(true, label),
            ended_session_ids: ended,
            revoked_authenticator_ids: revoked,
            compromised,
            voided_request_ids: voided,
        },
        events,
    ))
}

/// `POST …/repudiate` body: `part2` only while the account has no active
/// strong authenticator.
#[derive(Debug, Default, Deserialize, utoipa::ToSchema)]
pub struct RepudiateRequest {
    #[serde(default)]
    pub part2: Option<super::account_requests::types::Part2Body>,
}

/// `POST /api/me/security-events/{id}/repudiate {part2|null}` → 200
/// `RepudiationOutcome`.
#[utoipa::path(
    post,
    path = "/api/me/security-events/{id}/repudiate",
    tag = "auth",
    params(("id" = Uuid, Path, description = "Security event id")),
    request_body = RepudiateRequest,
    responses(
        (status = 200, body = RepudiationOutcome),
        (status = 403, description = "REPUDIATE_NOT_ALLOWED, STEP_UP_REQUIRED or AUTHENTICATOR_TOO_NEW {allowed_at}"),
        (status = 409, description = "EVENT_ALREADY_REPUDIATED"),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip_all, fields(user_id = %auth.id, event_id = %id))]
pub async fn repudiate(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(id): Path<Uuid>,
    body: Option<Json<RepudiateRequest>>,
) -> AuthResult<Json<RepudiationOutcome>> {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let ctx = AuthCtx::from(&state);
    // Only the caller's own events (Flash r5 part 8 B-01): another
    // account's event is unknown before any lock is taken.
    let seen = {
        let mut conn = state.db.acquire().await?;
        event_row(&mut conn, id, false)
            .await?
            .filter(|e| e.subject_id == auth.id)
            .ok_or_else(|| AuthError::NotFound("event".into()))?
    };
    let routes: Vec<AuthenticatorRef> = authenticator_of(&seen).into_iter().collect();
    let mut tx = state.db.begin().await?;
    crate::approvals::transition::lock_route_change(&mut tx, auth.id, &[], &routes)
        .await
        .map_err(|e| match e {
            crate::approvals::transition::TransitionError::Db(d) => AuthError::Database(d),
            _ => AuthError::ServiceUnavailable,
        })?;
    let ev = event_row(&mut tx, id, false)
        .await?
        .filter(|e| e.subject_id == auth.id)
        .ok_or_else(|| AuthError::NotFound("event".into()))?;
    if !REPUDIABLE.contains(&ev.event_type.as_str()) {
        return Err(AuthError::RepudiateNotAllowed);
    }
    if ev.repudiated_at.is_some() {
        return Err(AuthError::EventAlreadyRepudiated);
    }
    let part2 = body
        .part2
        .map(super::account_requests::types::Part2Body::into_factor)
        .transpose()?;
    let target = OwnerTarget {
        subject: auth.id,
        action: StepUpAction::EventRepudiate,
        target: StepUpTarget::Id(id),
        event_at: Some(ev.created_at),
        // The event's own authenticator never vouches for its repudiation.
        created_by_event: authenticator_of(&ev).into_iter().collect(),
    };
    let by = authorize(&mut tx, &ctx, &auth, &target, part2, || {
        AuthError::RepudiateNotAllowed
    })
    .await?;
    if !matches!(
        by,
        OwnerAuthority::Part1 { .. } | OwnerAuthority::Part2 { .. }
    ) {
        return Err(AuthError::RepudiateNotAllowed);
    }
    let (out, events) = repudiate_tx(&mut tx, &ctx, id, &by).await?;
    tx.commit().await?;
    spawn_delivery(&state, events);
    crate::security_events::notices::spawn_pending_delivery(&state);
    Ok(Json(out))
}

/// Whether "That wasn't me" is usable for `reader` on `ev`, and how
/// (`step_up` / `part2`), with the B.6.6 warning.
pub async fn repudiate_action(
    conn: &mut PgConnection,
    reader: &AuthUser,
    ev: &crate::security_events::SecurityEvent,
    delay_hours: i64,
) -> sqlx::Result<Option<(String, Option<String>)>> {
    if ev.subject_id != reader.id
        || ev.repudiated_at.is_some()
        || !REPUDIABLE.contains(&ev.event_type.as_str())
    {
        return Ok(None);
    }
    let event_auth = ev.authenticator.as_ref().map(|a| a.id);
    // Part 1: an active strong authenticator older than the event that is
    // not its subject.
    let older: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM approval_devices
                         WHERE user_id = $1 AND state = 'active' AND created_at < $2
                           AND id IS DISTINCT FROM $3)
             OR EXISTS (SELECT 1 FROM passkeys
                         WHERE user_id = $1 AND state = 'active' AND created_at < $2
                           AND id IS DISTINCT FROM $3)",
    )
    .bind(reader.id)
    .bind(ev.created_at)
    .bind(event_auth)
    .fetch_one(&mut *conn)
    .await?;
    let via = if older {
        // Decided for the account, not for this session: a report that
        // would revoke a live authenticator is listed only when some older
        // authenticator of the account may act against it now.
        let event_ref = ev.authenticator.as_ref().and_then(|a| {
            Some(AuthenticatorRef {
                kind: AuthenticatorKind::parse(&a.kind)?,
                id: a.id,
            })
        });
        if let Some(target) = revoke_target(&ev.event_type, &ev.details, event_ref) {
            if super::strong::is_live(conn, target).await?
                && !super::strong::some_may_act_against(
                    conn,
                    reader.id,
                    ev.created_at,
                    target,
                    delay_hours,
                )
                .await?
            {
                return Ok(None);
            }
        }
        "step_up"
    } else {
        let any_strong = super::strong::active_strong_count(conn, reader.id)
            .await
            .unwrap_or(1);
        let session_older = reader
            .session
            .as_ref()
            .is_some_and(|s| s.created_at < ev.created_at);
        if any_strong == 0 && session_older {
            "part2"
        } else {
            return Ok(None);
        }
    };
    // B.6.6: an open request of the account that used a factor this would
    // mark compromised.
    let compromises: Vec<&str> = match ev.event_type.as_str() {
        // Only the generations the sign-in recorded would be compromised.
        "sign_in" => ev.details["factors"]
            .as_array()
            .map(|a| a.iter().filter_map(|f| f["factor"].as_str()).collect())
            .unwrap_or_default(),
        "sign_in_not_finished" => ev.details["factors"]
            .as_array()
            .map(|a| a.iter().filter_map(|f| f["factor"].as_str()).collect())
            .unwrap_or_default(),
        "authenticator_added" if ev.details["type"] == "totp" => vec!["totp"],
        "password_set" | "password_changed" => vec!["password"],
        _ => Vec::new(),
    };
    let mut warning = None;
    if !compromises.is_empty() {
        let open: Option<(String, serde_json::Value)> = sqlx::query_as(
            "SELECT purpose, factors FROM account_requests
              WHERE user_id = $1 AND state IN ('waiting', 'ready')",
        )
        .bind(reader.id)
        .fetch_optional(&mut *conn)
        .await?;
        if let Some((purpose, f)) = open {
            let used = f.as_array().is_some_and(|a| {
                a.iter().any(|x| {
                    x["factor"]
                        .as_str()
                        .is_some_and(|n| compromises.contains(&n))
                })
            });
            if used {
                warning = Some(if purpose == "bootstrap" {
                    "voids_own_bootstrap".to_string()
                } else {
                    "voids_own_request".to_string()
                });
            }
        }
    }
    Ok(Some((via.to_string(), warning)))
}
