//! `kaiku-admin` recovery commands (F6 item 4; L1b Task 28).
//!
//! Each runs as one B.7 transition with `Actor::Cli` under the account lock,
//! writes its `cli.*` audit row and records its C28 event (high events reach
//! the account's contact and every admin).
//! They work on admin accounts too.

use uuid::Uuid;

use super::{account, audit, deliver, CliCtx, CliIo};
use crate::approvals::transition::lock_accounts;
use crate::auth::factors::{self, ExitPath, Factor};
use crate::security_events::{record, Actor, EventType, NewSecurityEvent};

/// Clear a throttled or compromised password or TOTP (B.1 exit `cli`) and
/// its per-account counter.
pub async fn factor_reset(
    ctx: &CliCtx,
    username: &str,
    factor: Factor,
    io: &mut impl CliIo,
) -> anyhow::Result<()> {
    let mut tx = ctx.db.begin().await?;
    let user = account(&mut tx, username).await?;
    lock_accounts(&mut tx, &[user]).await?;
    let before = factors::states(&mut tx, user).await?;
    let was = match factor {
        Factor::Password => before.password.state,
        Factor::Totp => before.totp.state,
        Factor::RecoveryCodes => anyhow::bail!("Recovery codes have no throttle to reset."),
    };
    let changed = factors::clear_throttle_tx(&mut tx, user, factor, ExitPath::Cli).await?;
    audit(
        &mut tx,
        "cli.factor.reset",
        user,
        serde_json::json!({ "factor": factor.as_str(), "changed": changed }),
    )
    .await?;
    let mut events = Vec::new();
    if changed {
        // C28: `factor_restored` (high) / `throttle_reset` (normal).
        let event_type = if was == factors::FactorState::Compromised {
            EventType::FactorRestored
        } else {
            EventType::ThrottleReset
        };
        events.push(
            record(
                &mut tx,
                NewSecurityEvent::new(
                    user,
                    event_type,
                    Actor::Cli,
                    serde_json::json!({ "factor": factor.as_str(), "by": "cli" }),
                ),
            )
            .await?,
        );
    }
    // The counter is reset before the commit, while the account lock is
    // held: effects of an earlier failure that wait for this lock then see
    // the new epoch and do not apply.
    reset_counters(ctx, username, user, before.totp.generation, Some(factor)).await?;
    tx.commit()
        .await
        .map_err(|e| commit_failed(e, username, "counter", "was"))?;
    deliver(ctx, events).await;
    io.print(&if changed {
        format!("The {} of {username} is active again.", factor.as_str())
    } else {
        format!("The {} of {username} was not blocked.", factor.as_str())
    });
    Ok(())
}

/// Clear the throttles of password and TOTP and their counters.
pub async fn throttle_reset(
    ctx: &CliCtx,
    username: &str,
    io: &mut impl CliIo,
) -> anyhow::Result<()> {
    let mut tx = ctx.db.begin().await?;
    let user = account(&mut tx, username).await?;
    lock_accounts(&mut tx, &[user]).await?;
    let st = factors::states(&mut tx, user).await?;
    // Codex r2 M11: a delay held only in Valkey is a reset too.
    let delayed = counters_present(ctx, username, user, st.totp.generation).await?;
    let mut cleared = Vec::new();
    for (f, state) in [
        (Factor::Password, st.password.state),
        (Factor::Totp, st.totp.state),
    ] {
        if state == factors::FactorState::Throttled
            && factors::clear_throttle_tx(&mut tx, user, f, ExitPath::Cli).await?
        {
            cleared.push(f.as_str());
        }
    }
    audit(
        &mut tx,
        "cli.throttle.reset",
        user,
        serde_json::json!({ "cleared": cleared }),
    )
    .await?;
    for f in delayed {
        if !cleared.contains(&f) {
            cleared.push(f);
        }
    }
    let mut events = Vec::new();
    for f in &cleared {
        events.push(
            record(
                &mut tx,
                NewSecurityEvent::new(
                    user,
                    EventType::ThrottleReset,
                    Actor::Cli,
                    serde_json::json!({ "factor": f, "by": "cli" }),
                ),
            )
            .await?,
        );
    }
    // Before the commit, under the account lock (see `factor_reset`).
    reset_counters(ctx, username, user, st.totp.generation, None).await?;
    tx.commit()
        .await
        .map_err(|e| commit_failed(e, username, "counters", "were"))?;
    deliver(ctx, events).await;
    io.print(&format!(
        "Cleared the sign-in delays of {username}{}.",
        if cleared.is_empty() {
            String::new()
        } else {
            format!(" ({})", cleared.join(", "))
        }
    ));
    Ok(())
}

/// The factors whose per-account counter holds failures or a delay (a
/// counter a success cleared is none, Fable r4 c).
/// The TOTP generation comes from the caller's transaction: no second pool
/// connection while it holds the account lock (Flash r5).
/// If the store does not answer, the command fails before it changes
/// anything.
async fn counters_present(
    ctx: &CliCtx,
    username: &str,
    user: Uuid,
    generation: i64,
) -> anyhow::Result<Vec<&'static str>> {
    use crate::ratelimit::account::CounterKey;
    let mut out = Vec::new();
    for (name, key) in [
        ("password", CounterKey::password(username)),
        ("totp", CounterKey::totp(user, generation)),
    ] {
        match counter_holds_something(ctx, &key).await {
            Ok(true) => out.push(name),
            Ok(false) => {}
            Err(e) => {
                tracing::warn!(error = %e, user_id = %user, "a sign-in counter could not be read");
                return Err(store_did_not_answer(username));
            }
        }
    }
    Ok(out)
}

/// `count > 0` or a `next` delay; the store's error when it does not
/// answer (the command then stops before it changes anything).
async fn counter_holds_something(
    ctx: &CliCtx,
    key: &crate::ratelimit::account::CounterKey,
) -> Result<bool, fred::error::Error> {
    use fred::interfaces::HashesInterface;
    let (count, next): (Option<i64>, Option<i64>) = ctx
        .redis
        .hmget(key.redis_key(), vec!["count", "next"])
        .await?;
    Ok(count.unwrap_or(0) > 0 || next.is_some())
}

/// The error of a command that stopped before it changed anything because
/// the counter store did not answer.
fn store_did_not_answer(username: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "The sign-in counter store did not answer, so nothing was changed for {username}."
    )
}

/// A CLI reset starts a new epoch on each counter instead of deleting it,
/// so effects scheduled before it never match again. Called
/// inside the command's transaction under the account lock; `generation`
/// is the TOTP generation read there (no second pool connection). If the
/// store does not answer, the command fails before its commit and says so:
/// a counter it reset before the failure stays reset, and a reset whose
/// answer did not arrive may still have taken effect.
async fn reset_counters(
    ctx: &CliCtx,
    username: &str,
    user: Uuid,
    generation: i64,
    only: Option<Factor>,
) -> anyhow::Result<()> {
    use crate::ratelimit::account::{AccountLimiter, CounterKey};
    let limiter = AccountLimiter::new(&ctx.redis);
    let mut keys = Vec::new();
    if only.is_none_or(|f| f == Factor::Password) {
        keys.push(CounterKey::password(username));
    }
    if only.is_none_or(|f| f == Factor::Totp) {
        keys.push(CounterKey::totp(user, generation));
    }
    for (i, key) in keys.iter().enumerate() {
        if let Err(e) = limiter.reset_epoch(key).await {
            tracing::warn!(error = %e, user_id = %user, "a sign-in counter could not be reset");
            // Only the password counter comes before another one.
            return Err(if i == 0 {
                anyhow::anyhow!(
                    "The sign-in counter store did not answer. Nothing was saved for \
                     {username}, but the counter may have been reset all the same. Run the \
                     command again."
                )
            } else {
                anyhow::anyhow!(
                    "The sign-in counter store did not answer. The password counter of \
                     {username} was already reset and the code's counter may have been reset \
                     too; nothing else was saved. Run the command again."
                )
            });
        }
    }
    Ok(())
}

/// The error of a commit the database did not confirm after the command
/// had reset its counters: the database's error behind a sentence that
/// says what the command knows.
fn commit_failed(e: sqlx::Error, username: &str, counters: &str, were: &str) -> anyhow::Error {
    anyhow::Error::new(e).context(format!(
        "The database did not confirm the reset, but the sign-in {counters} of {username} \
         {were} already reset. Run the command again."
    ))
}

/// Turn phone confirmations (`may_approve`) on or off.
pub async fn may_approve(
    ctx: &CliCtx,
    username: &str,
    on: bool,
    io: &mut impl CliIo,
) -> anyhow::Result<()> {
    let mut tx = ctx.db.begin().await?;
    let user = account(&mut tx, username).await?;
    lock_accounts(&mut tx, &[user]).await?;
    sqlx::query("UPDATE users SET may_approve = $2 WHERE id = $1")
        .bind(user)
        .bind(on)
        .execute(&mut *tx)
        .await?;
    audit(
        &mut tx,
        "cli.may_approve",
        user,
        serde_json::json!({ "may_approve": on }),
    )
    .await?;
    let event = record(
        &mut tx,
        NewSecurityEvent::new(
            user,
            EventType::MayApproveChanged,
            Actor::Cli,
            serde_json::json!({ "may_approve": on, "by": "cli" }),
        ),
    )
    .await?;
    tx.commit().await?;
    deliver(ctx, vec![event]).await;
    io.print(&format!(
        "Phone confirmations for {username} are {}.",
        if on { "on" } else { "off" }
    ));
    Ok(())
}

/// Name (or with `None` remove) the account's recovery contact.
pub async fn recovery_contact(
    ctx: &CliCtx,
    username: &str,
    contact: Option<&str>,
    io: &mut impl CliIo,
) -> anyhow::Result<()> {
    let auth = ctx.auth();
    let mut tx = ctx.db.begin().await?;
    let user = account(&mut tx, username).await?;
    let contact_id = match contact {
        Some(c) => Some(account(&mut tx, c).await?),
        None => None,
    };
    let (_, events) = crate::auth::recovery_contact::set_tx(
        &mut tx,
        &auth,
        user,
        contact_id,
        crate::auth::recovery_contact::ContactActor::Cli,
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    audit(
        &mut tx,
        "cli.recovery_contact",
        user,
        serde_json::json!({ "contact_user_id": contact_id }),
    )
    .await?;
    tx.commit().await?;
    deliver(ctx, events).await;
    io.print(&match contact {
        Some(c) => {
            format!("{c} is now the recovery contact of {username}; they confirm it in the app.")
        }
        None => format!("{username} has no recovery contact now."),
    });
    Ok(())
}

/// Remove the system admin role (and its open `admin` requests).
pub async fn admin_demote(ctx: &CliCtx, username: &str, io: &mut impl CliIo) -> anyhow::Result<()> {
    let auth = ctx.auth();
    let mut tx = ctx.db.begin().await?;
    let user = account(&mut tx, username).await?;
    // The admin route of every request that records this admin (Codex M7).
    crate::approvals::transition::lock_route_change(&mut tx, user, &[], &[]).await?;
    let n = sqlx::query("DELETE FROM system_admins WHERE user_id = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if n == 0 {
        anyhow::bail!("{username} is no admin.");
    }
    sqlx::query("DELETE FROM elevated_sessions WHERE user_id = $1")
        .bind(user)
        .execute(&mut *tx)
        .await?;
    crate::auth::account_requests::core::on_admin_demoted(&mut tx, &auth, user)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let event = record(
        &mut tx,
        NewSecurityEvent::new(
            user,
            EventType::AdminRoleRemoved,
            Actor::Cli,
            serde_json::json!({ "by_user_id": null }),
        ),
    )
    .await?;
    audit(&mut tx, "cli.admin.demote", user, serde_json::json!({})).await?;
    tx.commit().await?;
    deliver(ctx, vec![event]).await;
    io.print(&format!("{username} is no longer an admin."));
    Ok(())
}

/// Cancel an open account request (as the CLI; a `self` request's factor
/// generations are compromised as on any cancel).
pub async fn request_cancel(
    ctx: &CliCtx,
    request: Uuid,
    io: &mut impl CliIo,
) -> anyhow::Result<()> {
    let auth = ctx.auth();
    let mut tx = ctx.db.begin().await?;
    let row = crate::auth::account_requests::core::lock_by_id(&mut tx, request)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .ok_or_else(|| anyhow::anyhow!("No request {request}."))?;
    let events = crate::auth::account_requests::core::cancel_locked_tx(
        &mut tx,
        &auth,
        &row,
        &crate::auth::owner_rule::OwnerAuthority::Cli,
        crate::system_account::SYSTEM_USER_ID,
        Some("kaiku-admin"),
    )
    .await
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    audit(
        &mut tx,
        "cli.request.cancel",
        row.user_id,
        serde_json::json!({ "request_id": request }),
    )
    .await?;
    tx.commit().await?;
    deliver(ctx, events).await;
    io.print(&format!("Cancelled request {request}."));
    Ok(())
}
