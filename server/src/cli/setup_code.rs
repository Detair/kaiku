//! `kaiku-admin setup-code`: a new one-time server setup code for the first
//! account.
//!
//! Only while the server has no account of a person (the system account and
//! bots do not count). The new
//! code replaces the previous one at once (the running server reads it from
//! the database) and is valid 24 hours. It is printed here and nowhere else.

use super::{CliCtx, CliIo};
use crate::setup::code;
use crate::system_account::SYSTEM_USER_ID;

/// Issue and print a new server setup code.
pub async fn run(ctx: &CliCtx, io: &mut impl CliIo) -> anyhow::Result<()> {
    let mut tx = ctx.db.begin().await?;
    // The same lock as a first registration: no code is issued while one
    // is being created.
    sqlx::query("SELECT value FROM server_config WHERE key = 'setup_complete' FOR UPDATE")
        .execute(&mut *tx)
        .await?;
    if !code::no_accounts(&mut tx).await? {
        anyhow::bail!(
            "This server already has accounts; a server setup code is only for the first one. \
             An admin adds people in the app."
        );
    }
    let (setup_code, expires_at) =
        code::issue(&mut tx, ctx.config.auth_hmac_key.as_bytes()).await?;
    sqlx::query(
        "INSERT INTO system_audit_log (actor_id, action, target_type, target_id, details)
         VALUES ($1, 'cli.setup_code', 'server', NULL, '{}'::jsonb)",
    )
    .bind(SYSTEM_USER_ID)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    io.print(&format!(
        "Server setup code for the first account: {}\nValid until {}. It replaces any earlier code.",
        setup_code.display(),
        expires_at.format("%Y-%m-%d %H:%M UTC"),
    ));
    Ok(())
}
