//! `kaiku-admin devices list|remove <username> …` (SM4).

use uuid::Uuid;

use super::{account, audit, CliCtx, CliIo};
use crate::approvals::devices::{after_revoke, find, revoke_tx, RevokeReason};
use crate::approvals::error::ApprovalError;
use crate::auth::strong::AuthenticatorRef;
use crate::security_events::Actor;

fn when(t: Option<chrono::DateTime<chrono::Utc>>) -> String {
    t.map_or_else(
        || "never".to_string(),
        |t| t.format("%Y-%m-%d %H:%M UTC").to_string(),
    )
}

/// One key device or passkey with the authenticator it was added through.
#[derive(sqlx::FromRow)]
struct Listed {
    kind: String,
    id: Uuid,
    state: String,
    label: String,
    via: String,
    created_at: chrono::DateTime<chrono::Utc>,
    last_used_at: Option<chrono::DateTime<chrono::Utc>>,
    added_by_type: Option<String>,
    added_by_id: Option<Uuid>,
    /// The parent's id when it is a row of this account (else `None`).
    parent_id: Option<Uuid>,
    parent_label: Option<String>,
}

/// "added through …", "no parent" or "origin unknown". The parent's label
/// and id only when it is a row of this account.
fn origin(l: &Listed) -> String {
    match (l.added_by_type.as_deref(), l.added_by_id) {
        (Some("none"), _) => {
            "added through: nothing (set up without another phone or passkey)".into()
        }
        (Some(kind), Some(_)) => match l.parent_id {
            Some(id) => format!(
                "added through: {} '{}' {id}",
                kind_name(kind),
                l.parent_label.as_deref().unwrap_or("?")
            ),
            None => format!(
                "added through: a {} that is not among this account's phones and passkeys",
                kind_name(kind)
            ),
        },
        _ => "added through: unknown (set up before this was recorded)".into(),
    }
}

fn kind_name(kind: &str) -> &'static str {
    match kind {
        "key_device" => "key phone",
        _ => "passkey",
    }
}

/// Print the account's key devices and passkeys (every state), each with
/// what it was added through.
pub async fn list(ctx: &CliCtx, username: &str, io: &mut impl CliIo) -> anyhow::Result<()> {
    let mut tx = ctx.db.begin().await?;
    let user_id = account(&mut tx, username).await?;
    let rows: Vec<Listed> = sqlx::query_as(
        "WITH a AS (
             SELECT 'key_device'::text AS kind, id, state, label, enrolled_via AS via, created_at,
                    last_used_at, added_by_type, added_by_id
               FROM approval_devices WHERE user_id = $1
             UNION ALL
             SELECT 'passkey'::text, id, state, label,
                    CASE WHEN enrollment_id IS NOT NULL THEN 'setup link' ELSE 'passkey' END,
                    created_at, last_used_at, added_by_type, added_by_id
               FROM passkeys WHERE user_id = $1
         )
         SELECT a.*, p.id AS parent_id, p.label AS parent_label
           FROM a LEFT JOIN a p ON p.kind = a.added_by_type AND p.id = a.added_by_id
          ORDER BY a.kind = 'passkey', a.created_at, a.id",
    )
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;
    audit(&mut tx, "cli.devices.list", user_id, serde_json::json!({})).await?;
    tx.commit().await?;
    if !rows.iter().any(|r| r.kind == "key_device") {
        io.print(&format!("{username} has no key phones."));
    }
    let mut passkey_heading = false;
    for d in rows {
        if d.kind == "passkey" && !passkey_heading {
            io.print("Passkeys (remove them in the admin panel or the account's settings):");
            passkey_heading = true;
        }
        io.print(&format!(
            "{}  {:<8} '{}'  via {}  added {}  last used {}",
            d.id,
            d.state,
            d.label,
            d.via,
            when(Some(d.created_at)),
            when(d.last_used_at),
        ));
        io.print(&format!("    {}", origin(&d)));
    }
    Ok(())
}

/// "(through <kind> '<label>' <id>)" for a `{type, id, label}` object.
fn through_text(t: &serde_json::Value) -> String {
    format!(
        "(through {} '{}' {})",
        kind_name(t["type"].as_str().unwrap_or("")),
        t["label"].as_str().unwrap_or("?"),
        t["id"].as_str().unwrap_or("?"),
    )
}

/// " (through …)" behind a line whose `by` is not the removed one itself
/// (the same kind and the same id).
fn by_suffix(item: &serde_json::Value, removed: AuthenticatorRef) -> String {
    match item.get("by") {
        Some(by)
            if by.is_object()
                && !(by["type"].as_str() == Some(removed.as_str())
                    && by["id"].as_str() == Some(removed.id.to_string().as_str())) =>
        {
            format!(" {}", through_text(by))
        }
        _ => String::new(),
    }
}

/// The readable lines of what the removal of `removed` names (its event's
/// `details`).
#[must_use]
pub fn describe_named(details: &serde_json::Value, removed: AuthenticatorRef) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(keys) = details["replaced_keys"].as_array() {
        for k in keys {
            out.push(format!(
                "It replaced an earlier key of the same install: '{}' {}, added {}, replaced {}. \
                 What was added or set through that key is included.",
                k["label"].as_str().unwrap_or("?"),
                k["id"].as_str().unwrap_or("?"),
                k["created_at"].as_str().unwrap_or("?"),
                k["revoked_at"].as_str().unwrap_or("?"),
            ));
        }
    }
    let authenticators = |key: &str, out: &mut Vec<String>, heading: &str| {
        if let Some(items) = details[key].as_array().filter(|a| !a.is_empty()) {
            out.push(heading.to_string());
            for i in items {
                let through = match i.get("through") {
                    Some(t) if t.is_object() => format!("  {}", through_text(t)),
                    _ => String::new(),
                };
                out.push(format!(
                    "  {} '{}'  {}  added {}{through}",
                    kind_name(i["type"].as_str().unwrap_or("")),
                    i["label"].as_str().unwrap_or("?"),
                    i["id"].as_str().unwrap_or("?"),
                    i["created_at"].as_str().unwrap_or("?"),
                ));
            }
        }
    };
    authenticators(
        "added_through",
        &mut out,
        "Added through it and still active (not removed; remove what the person does not know):",
    );
    authenticators(
        "maybe_added_through",
        &mut out,
        "May have been added through it (origin not recorded, added after it):",
    );
    if let Some(c) = details["recovery_contact_set_through"].as_object() {
        out.push(format!(
            "The recovery contact was set through it: {} ({}).{}",
            c.get("username").and_then(|v| v.as_str()).unwrap_or("?"),
            c.get("user_id").and_then(|v| v.as_str()).unwrap_or("?"),
            by_suffix(&details["recovery_contact_set_through"], removed),
        ));
    }
    for (key, what) in [
        (
            "password_set_through",
            "The current password was set through it ({}): set a new one.",
        ),
        (
            "totp_set_through",
            "The current authenticator app was set up through it ({}): set it up again.",
        ),
        (
            "recovery_codes_set_through",
            "The current recovery codes were created through it ({}): create new ones.",
        ),
    ] {
        if let Some(f) = details[key].as_object() {
            out.push(format!(
                "{}{}",
                what.replace(
                    "{}",
                    f.get("set_at").and_then(|v| v.as_str()).unwrap_or("?"),
                ),
                by_suffix(&details[key], removed),
            ));
        }
    }
    if let Some(items) = details["maybe_identities_linked_through"]
        .as_array()
        .filter(|a| !a.is_empty())
    {
        out.push("Sign-in providers that may have been linked through it:".to_string());
        for i in items {
            out.push(format!(
                "  {}  {}{}",
                i["provider"].as_str().unwrap_or("?"),
                i["id"].as_str().unwrap_or("?"),
                by_suffix(i, removed),
            ));
        }
    }
    let nothing_named = out.is_empty();
    if let Some(p) = details["removed_was_added_through"].as_object() {
        out.push(format!(
            "It was itself added through {} '{}'  {}  added {}{}.",
            kind_name(p.get("type").and_then(|v| v.as_str()).unwrap_or("")),
            p.get("label").and_then(|v| v.as_str()).unwrap_or("?"),
            p.get("id").and_then(|v| v.as_str()).unwrap_or("?"),
            p.get("created_at").and_then(|v| v.as_str()).unwrap_or("?"),
            if p.get("active").and_then(serde_json::Value::as_bool) == Some(true) {
                " (still active)"
            } else {
                " (removed)"
            },
        ));
    }
    if nothing_named {
        out.push(
            "Nothing is recorded as added or set through it. Some phones and passkeys set up \
             before this version have no such record, and account requests and sessions on other \
             devices are not covered."
                .to_string(),
        );
    }
    out.push(
        "After a theft: renew the password, authenticator app and recovery codes, and cancel \
         open requests the person did not start. Passkeys are removed in the admin panel or \
         the account's settings, not with this tool."
            .to_string(),
    );
    out
}

/// Remove (revoke) a key device: its sessions end, its challenges and
/// grants are void, the account and all admins get a notice.
pub async fn remove(
    ctx: &CliCtx,
    username: &str,
    device: Uuid,
    io: &mut impl CliIo,
) -> anyhow::Result<()> {
    let auth = ctx.auth();
    let mut tx = ctx.db.begin().await?;
    let user_id = account(&mut tx, username).await?;
    // B.7: the account lock first, as every revoking route.
    crate::approvals::transition::lock_route_change(
        &mut tx,
        user_id,
        &[],
        &[crate::auth::strong::AuthenticatorRef::key_device(device)],
    )
    .await?;
    let row = find(&mut tx, device)
        .await?
        .filter(|d| d.user_id == user_id)
        .ok_or_else(|| anyhow::anyhow!("{username} has no key phone {device}."))?;
    let (revoked, event_ids) =
        match revoke_tx(&mut tx, &auth, row.id, RevokeReason::Cli, Actor::Cli).await {
            Ok(r) => r,
            Err(ApprovalError::KeyDeviceRevoked) => {
                anyhow::bail!("Key phone {device} was already removed.")
            }
            Err(e) => return Err(e.into()),
        };
    audit(
        &mut tx,
        "cli.devices.remove",
        user_id,
        serde_json::json!({ "key_device_id": revoked.id }),
    )
    .await?;
    // What the removal's notice names, read back from its event (the apps
    // released so far do not show it). Read and built before the commit: a
    // failure here rolls the removal back instead of skipping the notice and
    // the push clean-up of a committed revocation.
    let details: Option<serde_json::Value> = match event_ids.first() {
        Some(id) => {
            sqlx::query_scalar("SELECT details FROM security_events WHERE id = $1")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?
        }
        None => None,
    };
    let state = ctx.app_state()?;
    tx.commit().await?;
    after_revoke(&state, user_id, row.device_id, event_ids).await;
    io.print(&format!(
        "Removed '{}' from {username}; its sessions have ended.",
        revoked.label
    ));
    if let Some(details) = details {
        for line in describe_named(&details, AuthenticatorRef::key_device(row.id)) {
            io.print(&line);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(added_by_type: &str, parent_id: Option<Uuid>) -> Listed {
        Listed {
            kind: "key_device".into(),
            id: Uuid::new_v4(),
            state: "active".into(),
            label: "Phone".into(),
            via: "own".into(),
            created_at: chrono::Utc::now(),
            last_used_at: None,
            added_by_type: Some(added_by_type.into()),
            added_by_id: Some(Uuid::from_u128(7)),
            parent_id,
            parent_label: parent_id.map(|_| "Old phone".to_string()),
        }
    }

    /// A stored parent that is not a row of the account: neither its id nor
    /// a label is printed.
    #[test]
    fn origin_prints_only_a_parent_of_the_account() {
        let foreign = origin(&listed("key_device", None));
        assert_eq!(
            foreign,
            "added through: a key phone that is not among this account's phones and passkeys"
        );
        assert!(!foreign.contains(&Uuid::from_u128(7).to_string()));
        let own = origin(&listed("passkey", Some(Uuid::from_u128(7))));
        assert_eq!(
            own,
            format!("added through: passkey 'Old phone' {}", Uuid::from_u128(7))
        );
    }

    /// The suffix is left out only for the removed one itself: a `by` of
    /// the other kind with the same id keeps it.
    #[test]
    fn by_suffix_compares_kind_and_id() {
        let id = Uuid::from_u128(9);
        let item = |kind: &str| serde_json::json!({"set_at": "t", "by": {"type": kind, "id": id, "label": "Same id"}});
        let removed = AuthenticatorRef::key_device(id);
        assert_eq!(by_suffix(&item("key_device"), removed), "");
        assert_eq!(
            by_suffix(&item("passkey"), removed),
            format!(" (through passkey 'Same id' {id})")
        );
    }
}
