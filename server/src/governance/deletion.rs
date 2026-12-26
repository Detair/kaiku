//! Account Deletion Worker
//!
//! Processes accounts whose 30-day grace period has expired.
//! Collects S3 objects, then deletes the user row — DB cascades and
//! SET NULL handle the rest.

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::queries;
use crate::approvals::transition::lock_accounts;
use crate::chat::S3Client;

/// S3 keys of a user's own files. Those of their messages are queued in the
/// transaction instead (`storage_pending_deletes`).
struct UserS3Objects {
    /// Avatar image key (e.g. `avatars/{user_id}/...`).
    avatar_key: Option<String>,
    /// Data export archive keys.
    export_keys: Vec<String>,
}

/// Collect all S3 keys associated with a user.
async fn collect_user_s3_keys(
    conn: &mut PgConnection,
    user_id: Uuid,
) -> sqlx::Result<UserS3Objects> {
    // Avatar — avatar_url stores a full URL, extract the S3 key portion
    let avatar_key = queries::get_user_avatar_url(&mut *conn, user_id)
        .await?
        .and_then(|url| url.find("avatars/").map(|pos| url[pos..].to_string()));

    // Data export archives
    let export_keys = queries::list_user_export_s3_keys(&mut *conn, user_id).await?;

    Ok(UserS3Objects {
        avatar_key,
        export_keys,
    })
}

/// Delete collected S3 objects, logging but not failing on individual errors.
async fn delete_s3_objects(s3: &S3Client, objects: &UserS3Objects, user_id: Uuid) {
    let all_keys = objects.avatar_key.iter().chain(&objects.export_keys);

    for key in all_keys {
        if let Err(e) = s3.delete(key).await {
            tracing::warn!(
                user_id = %user_id,
                s3_key = %key,
                error = %e,
                "Failed to delete S3 object during account deletion"
            );
        }
    }
}

/// What became of one due account.
enum Outcome {
    /// Deleted; these files are still in storage. `attachments` more are
    /// queued for the object clean-up worker.
    Deleted {
        objects: UserS3Objects,
        attachments: usize,
    },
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

    // Collect S3 keys before deleting the user (FK relationships still intact)
    let objects = collect_user_s3_keys(&mut tx, user_id).await?;

    // Delete the user row — cascades handle everything:
    //   CASCADE: sessions, guild_members, channel_members, user_keys, user_roles,
    //            favorites, pins, read_state, preferences, friend_requests,
    //            mfa_backup_codes, password_reset_tokens, device_transfers,
    //            prekeys, user_blocks, user_reports, bot_installations, etc.
    //   SET NULL: messages.user_id, content filters, audit logs, etc.
    // The messages stay (anonymized), their files go: removing the
    // attachment rows queues the stored objects for deletion.
    let attachments =
        crate::chat::storage_cleanup::remove_attachments_of_user(&mut tx, user_id).await?;
    queries::delete_user(&mut *tx, user_id).await?;
    // Open connections of the account are fenced in the poll in which the
    // delete commits. This job has no room registry at hand: a voice peer of
    // the account is removed by its own socket, which the bump wakes.
    let ((), _fenced) = crate::ws::access::bump_after(
        crate::ws::access::AccessChange::AccountDeleted { user_id },
        tx.commit(),
    )
    .await?;
    Ok(Outcome::Deleted {
        objects,
        attachments: attachments.len(),
    })
}

/// Process accounts whose deletion grace period has expired.
///
/// For each due account:
/// 1. In one transaction: lock the account, check again that the deletion is due and that it owns
///    no server, collect S3 keys (avatar, exports), queue the files of the user's messages for
///    deletion, delete the user row (cascades handle DB cleanup, SET NULL anonymizes messages)
/// 2. After the commit, clean up S3 objects
///
/// An account that cannot be deleted is logged and tried again on the next
/// run; the others are processed.
pub async fn process_pending_deletions(pool: &PgPool, s3: &Option<S3Client>) -> anyhow::Result<()> {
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

        let (s3_objects, attachments) = match delete_due_account(pool, *user_id).await {
            Ok(Outcome::Deleted {
                objects,
                attachments,
            }) => (objects, attachments),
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

        // Clean up S3 objects (best-effort, logged on failure)
        if let Some(s3) = s3 {
            delete_s3_objects(s3, &s3_objects, *user_id).await;
        }

        tracing::info!(
            user_id = %user_id,
            username = %username,
            attachments_queued = attachments,
            exports_cleaned = s3_objects.export_keys.len(),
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
