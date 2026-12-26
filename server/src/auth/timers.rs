//! The minute sweep of the login state machines (spec B.7 rule 3).
//!
//! One task runs [`run_once`] every 60 s. Its steps run in a fixed order;
//! later tasks append steps (expiring challenges, enrolments, …). A failing
//! step is logged and the loop continues; every step is idempotent, so the
//! next tick retries. No step waits for a push service: the pushes of the
//! notice steps are sent by background tasks after their commits.

use std::time::Duration;

use crate::api::AppState;
use crate::util::keep_running;

/// Interval between two sweeps.
pub const SWEEP_INTERVAL: Duration = Duration::from_mins(1);

/// Start the sweep.
pub fn spawn(state: AppState) -> tokio::task::JoinHandle<()> {
    tokio::spawn(keep_running("auth_timers", async move || {
        let mut interval = tokio::time::interval(SWEEP_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            if let Err(e) = run_once(&state).await {
                tracing::warn!(error = %e, "auth sweep step failed; retrying next minute");
            }
        }
    }))
}

/// One sweep: every step in order. The first failing step's error is
/// returned after all steps ran.
#[tracing::instrument(skip(state))]
pub async fn run_once(state: &AppState) -> anyhow::Result<()> {
    let mut first_err: Option<anyhow::Error> = None;

    // 1. Deliver security notices left undelivered (DC11 outbox).
    match crate::security_events::notices::deliver_pending(state).await {
        Ok(n) if n > 0 => tracing::debug!(count = n, "sweep delivered pending notices"),
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(error = %e, "sweep: notice delivery failed");
            first_err.get_or_insert(e);
        }
    }

    // 1b. One follow-up push per notice whose push was held back.
    match crate::security_events::notices::push_due_follow_ups(state).await {
        Ok(n) if n > 0 => tracing::debug!(count = n, "sweep sent follow-up notice pushes"),
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(error = %e, "sweep: follow-up notice pushes failed");
            first_err.get_or_insert(e);
        }
    }

    // 2. Expire challenges past their deadline (B.2).
    match state.db.acquire().await {
        Ok(mut conn) => {
            if let Err(e) = crate::approvals::core::expire_due(&mut conn).await {
                tracing::warn!(error = %e, "sweep: challenge expiry failed");
                first_err.get_or_insert_with(|| e.into());
            }
            // 3. Enrolments whose setup token or code is past due (SM2).
            if let Err(e) = crate::approvals::enrollments::expire_due(&mut conn).await {
                tracing::warn!(error = %e, "sweep: enrolment expiry failed");
                first_err.get_or_insert_with(|| e.into());
            }
            // 4. Login attempts: dead claims reopen, past due expire (SM1).
            if let Err(e) = crate::auth::login_attempts::core::expire_due(&mut conn).await {
                tracing::warn!(error = %e, "sweep: login attempt expiry failed");
                first_err.get_or_insert_with(|| e.into());
            }
            // 5. Accounts whose registration ticket bound nothing (F8).
            if let Err(e) = crate::auth::registration::delete_unbound_due(&mut conn).await {
                tracing::warn!(error = %e, "sweep: unbound account clean-up failed");
                first_err.get_or_insert_with(|| e.into());
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "sweep: no connection for the expiry steps");
            first_err.get_or_insert_with(|| e.into());
        }
    }

    // 6. Account requests: ready soon, ready, admin completion, expiry (SM3).
    match crate::auth::account_requests::core::timers(&crate::auth::ctx::AuthCtx::from(state)).await
    {
        Ok(events) => crate::security_events::spawn_delivery(state, events),
        Err(e) => {
            tracing::warn!(error = %e, "sweep: account request timers failed");
            first_err.get_or_insert_with(|| anyhow::anyhow!(e.to_string()));
        }
    }

    // 7. `bootstrap_reminder` every 30 days while `bootstrap_open` (C28).
    match crate::auth::security_overview::bootstrap_reminders(&crate::auth::ctx::AuthCtx::from(
        state,
    ))
    .await
    {
        Ok(events) => crate::security_events::spawn_delivery(state, events),
        Err(e) => {
            tracing::warn!(error = %e, "sweep: bootstrap reminders failed");
            first_err.get_or_insert_with(|| anyhow::anyhow!(e.to_string()));
        }
    }

    // 8. No account and no valid server setup code (the clean-up above removed an unbound first
    //    account, every account was deleted, or the code expired): a new code and its line, as at
    //    start.
    match crate::setup::code::ensure_code(
        &state.db,
        state.config.auth_hmac_key.as_bytes(),
        &mut std::io::stdout(),
    )
    .await
    {
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(error = %e, "sweep: server setup code check failed");
            first_err.get_or_insert_with(|| e.into());
        }
    }

    first_err.map_or(Ok(()), Err)
}
