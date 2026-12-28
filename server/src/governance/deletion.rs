//! Account Deletion Worker
//!
//! Processes accounts whose 30-day grace period has expired.
//! Queues their files for deletion and deletes the user row in one
//! transaction — DB cascades and SET NULL handle the rest.

use sqlx::PgPool;
use uuid::Uuid;

use super::queries;
use crate::approvals::transition::lock_accounts;

/// What became of one due account.
enum Outcome {
    /// Deleted; this many files are queued for the object clean-up worker.
    Deleted { files: usize },
    /// No longer scheduled (cancelled) or already gone.
    NotDue,
    /// Kept, with its schedule, because it owns these servers.
    OwnsGuilds(Vec<(Uuid, String)>),
}

/// Delete one account in one transaction, after checking under its lock
/// that it is still due and owns no server.
async fn delete_due_account(pool: &PgPool, user_id: Uuid) -> sqlx::Result<Outcome> {
    let mut tx = pool.begin().await?;
    // A cancel that committed first is seen below; a later one waits for
    // this transaction and then finds no account.
    lock_accounts(&mut tx, &[user_id]).await?;
    if !queries::is_deletion_due(&mut *tx, user_id).await? {
        return Ok(Outcome::NotDue);
    }
    let guilds = queries::lock_owned_guilds(&mut tx, user_id).await?;
    if !guilds.is_empty() {
        return Ok(Outcome::OwnsGuilds(guilds));
    }

    // While the rows that name them still exist.
    let files = crate::chat::storage_cleanup::remove_files_of_user(&mut tx, user_id).await?;

    // Delete the user row — cascades handle everything:
    //   CASCADE: sessions, guild_members, channel_members, user_keys, user_roles,
    //            favorites, pins, read_state, preferences, friend_requests,
    //            mfa_backup_codes, password_reset_tokens, device_transfers,
    //            prekeys, user_blocks, user_reports, bot_installations, etc.
    //   SET NULL: messages.user_id, content filters, audit logs, etc.
    queries::delete_user(&mut *tx, user_id).await?;
    // Open connections of the account are fenced in the poll in which the
    // delete commits. This job has no room registry at hand: a voice peer of
    // the account is removed by its own socket, which the bump wakes.
    let ((), _fenced) = crate::ws::access::bump_after(
        crate::ws::access::AccessChange::AccountDeleted { user_id },
        tx.commit(),
    )
    .await?;
    Ok(Outcome::Deleted { files: files.len() })
}

/// Process accounts whose deletion grace period has expired.
///
/// For each due account,
/// in one transaction, lock the account, check again that the deletion is due and that it owns no
/// server, queue its files (message attachments, exports, avatar) for the object clean-up worker
/// and delete the user row (cascades handle DB cleanup, SET NULL anonymizes messages).
///
/// An account that cannot be deleted is logged and tried again on the next
/// run; the others are processed.
pub async fn process_pending_deletions(pool: &PgPool) -> anyhow::Result<()> {
    let due_users = queries::list_due_deletions(pool).await?;

    if due_users.is_empty() {
        return Ok(());
    }

    let mut deleted = 0;
    for (user_id, username) in &due_users {
        tracing::info!(
            user_id = %user_id,
            username = %username,
            "Processing account deletion"
        );

        let files = match delete_due_account(pool, *user_id).await {
            Ok(Outcome::Deleted { files }) => files,
            Ok(Outcome::NotDue) => {
                tracing::info!(user_id = %user_id, "Account deletion no longer due, skipping");
                continue;
            }
            Ok(Outcome::OwnsGuilds(guilds)) => {
                tracing::warn!(
                    user_id = %user_id,
                    guilds = ?guilds,
                    "Account is due for deletion but owns servers, skipping"
                );
                continue;
            }
            Err(e) => {
                tracing::error!(user_id = %user_id, error = %e, "Account deletion failed");
                continue;
            }
        };
        deleted += 1;

        tracing::info!(
            user_id = %user_id,
            username = %username,
            files_queued = files,
            "Account deletion completed"
        );
    }

    tracing::info!(
        due = due_users.len(),
        deleted,
        "Processed pending account deletions"
    );

    Ok(())
}
