//! The one-time server setup code for the first account of a server.
//!
//! While the server has no account of a person (the system account and bot
//! accounts do not count), creating the first one needs this code. The server
//! makes one at start, and again whenever it has no account and no valid code
//! (the minute sweep, e.g. after the clean-up removed an unbound first
//! account); `kaiku-admin setup-code` makes one on request. Only a keyed hash
//! and the expiry are stored (`server_config.setup_code`); a new code
//! replaces the old one, the first account clears it in its own transaction.
//!
//! The code is 20 characters from the base32 alphabet (100 bits), shown in
//! groups of four. Its line is written straight to standard output, never
//! through `tracing`: no log filter can hide it, and neither the stored log
//! nor the telemetry export can see it. It never appears in an error, an
//! event or a metric.

use std::io::Write;

use chrono::{DateTime, Duration, Utc};
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sqlx::{PgConnection, PgPool};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::approvals::secrets::{b64u_decode, b64u_encode, ct_eq, keyed_hash, SecretPurpose};

/// The `server_config` key holding the hash and the expiry (or `null`).
pub const CONFIG_KEY: &str = "setup_code";
/// A code is valid this long.
pub const VALID_HOURS: i64 = 24;
/// Characters in a code.
const LEN: usize = 20;
/// RFC 4648 base32: no 0/1/8/9, so no O/0 or I/1 confusion.
const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// A setup code in its canonical form (20 upper-case characters).
///
/// `Debug` prints `[REDACTED]`; the characters are zeroized on drop.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct SetupCode(String);

impl SetupCode {
    /// A fresh code from the operating system's CSPRNG.
    #[must_use]
    pub fn random() -> Self {
        let mut bytes = [0u8; LEN];
        OsRng.fill_bytes(&mut bytes);
        // 256 is a multiple of 32: every character is equally likely.
        let code = bytes
            .iter()
            .map(|b| char::from(ALPHABET[usize::from(b & 31)]))
            .collect();
        bytes.zeroize();
        Self(code)
    }

    /// Accept what a person typed: case, spaces and dashes do not matter.
    /// Anything that cannot be a code is `None`.
    #[must_use]
    pub fn parse(input: &str) -> Option<Self> {
        let code: String = input
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '-')
            .map(|c| c.to_ascii_uppercase())
            .collect();
        let valid = code.len() == LEN && code.bytes().all(|b| ALPHABET.contains(&b));
        valid.then_some(Self(code))
    }

    /// The code in groups of four: `XXXX-XXXX-XXXX-XXXX-XXXX`.
    #[must_use]
    pub fn display(&self) -> String {
        self.0
            .as_bytes()
            .chunks(4)
            .map(|c| std::str::from_utf8(c).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("-")
    }

    fn hash(&self, key: &[u8; 32]) -> [u8; 32] {
        keyed_hash(key, SecretPurpose::SetupCode, self.0.as_bytes())
    }
}

impl std::fmt::Debug for SetupCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// What `server_config.setup_code` holds.
#[derive(Serialize, Deserialize)]
struct Stored {
    hash: String,
    expires_at: DateTime<Utc>,
}

/// The one predicate behind [`no_accounts`] and [`first_run_state`].
macro_rules! no_accounts_sql {
    () => {
        "SELECT NOT EXISTS (SELECT 1 FROM users WHERE NOT is_system AND NOT is_bot)"
    };
}

/// Whether the server has no account of a person.
///
/// The system account and bot accounts do not count; an unfinished
/// registration does, while its row exists. This is the one definition of
/// "no account": the registration, single sign-on, the start, the renewal,
/// the settings answer and the CLI all use it.
pub async fn no_accounts(conn: &mut PgConnection) -> sqlx::Result<bool> {
    sqlx::query_scalar(no_accounts_sql!()).fetch_one(conn).await
}

/// Whether the server has no account and what code is stored, read in one
/// statement, so both come from the same moment.
pub struct FirstRunState {
    /// As [`no_accounts`].
    pub no_accounts: bool,
    stored: Option<serde_json::Value>,
}

impl FirstRunState {
    /// As [`matches`], on the stored value read with this state.
    #[must_use]
    pub fn code_matches(&self, key: &[u8; 32], presented: Option<&str>) -> bool {
        stored_matches(self.stored.as_ref(), key, presented)
    }
}

/// Read [`FirstRunState`] in one statement (one snapshot).
pub async fn first_run_state(conn: &mut PgConnection) -> sqlx::Result<FirstRunState> {
    let (no_accounts, stored): (bool, Option<serde_json::Value>) = sqlx::query_as(concat!(
        "SELECT (",
        no_accounts_sql!(),
        "), (SELECT value FROM server_config WHERE key = $1)"
    ))
    .bind(CONFIG_KEY)
    .fetch_one(conn)
    .await?;
    Ok(FirstRunState {
        no_accounts,
        stored,
    })
}

/// Make a new code and store its hash; the previous code stops working.
pub async fn issue(
    conn: &mut PgConnection,
    key: &[u8; 32],
) -> sqlx::Result<(SetupCode, DateTime<Utc>)> {
    let code = SetupCode::random();
    let expires_at = Utc::now() + Duration::hours(VALID_HOURS);
    let stored = Stored {
        hash: b64u_encode(&code.hash(key)),
        expires_at,
    };
    sqlx::query(
        "INSERT INTO server_config (key, value, updated_at) VALUES ($1, $2, NOW())
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = NOW()",
    )
    .bind(CONFIG_KEY)
    .bind(serde_json::to_value(&stored).map_err(|e| sqlx::Error::Encode(Box::new(e)))?)
    .execute(&mut *conn)
    .await?;
    Ok((code, expires_at))
}

/// Whether `presented` is the stored, unexpired code. Reads only; a missing,
/// malformed, wrong or expired code are all `false`.
pub async fn matches(
    conn: &mut PgConnection,
    key: &[u8; 32],
    presented: Option<&str>,
) -> sqlx::Result<bool> {
    if presented.and_then(SetupCode::parse).is_none() {
        return Ok(false);
    }
    let value: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT value FROM server_config WHERE key = $1")
            .bind(CONFIG_KEY)
            .fetch_optional(&mut *conn)
            .await?;
    Ok(stored_matches(value.as_ref(), key, presented))
}

/// The comparison behind [`matches`] and [`FirstRunState::code_matches`]:
/// whether `presented` is the code stored in `value` and unexpired.
fn stored_matches(
    value: Option<&serde_json::Value>,
    key: &[u8; 32],
    presented: Option<&str>,
) -> bool {
    let Some(code) = presented.and_then(SetupCode::parse) else {
        return false;
    };
    let Some(stored) = value.and_then(|v| Stored::deserialize(v).ok()) else {
        return false;
    };
    let Some(expected) = b64u_decode(&stored.hash) else {
        return false;
    };
    let equal = ct_eq(&code.hash(key), &expected);
    equal && stored.expires_at > Utc::now()
}

/// Clear the stored code (inside the transaction that creates the first
/// account, so a failed registration keeps it).
pub async fn clear(conn: &mut PgConnection) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE server_config SET value = 'null'::jsonb, updated_at = NOW() WHERE key = $1",
    )
    .bind(CONFIG_KEY)
    .execute(conn)
    .await?;
    Ok(())
}

/// The console line that shows a new code: one JSON line in the shape of the
/// server's own log lines (level WARN), so log tools show it with the rest.
#[must_use]
pub fn console_line(code: &SetupCode, expires_at: DateTime<Utc>) -> String {
    let message = format!(
        "First account: enter the server setup code {} (valid until {}; new code: kaiku-admin setup-code)",
        code.display(),
        expires_at.format("%Y-%m-%d %H:%M UTC"),
    );
    serde_json::json!({
        "timestamp": Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        "level": "WARN",
        "fields": { "message": message },
        "target": "vc_server::setup::code",
    })
    .to_string()
}

fn write_line(out: &mut impl Write, code: &SetupCode, expires_at: DateTime<Utc>) {
    let mut line = console_line(code, expires_at);
    line.push('\n');
    // Standard output only. A failed write cannot be reported anywhere else
    // without the code; `kaiku-admin setup-code` makes a new one.
    let _ = out.write_all(line.as_bytes()).and_then(|()| out.flush());
    line.zeroize();
}

/// At server start, make a new code only while the server has no account,
/// and write its line to `out` (the server passes standard output). With
/// accounts nothing is made. Returns whether a code was made.
pub async fn issue_at_start(
    db: &PgPool,
    key: &[u8; 32],
    out: &mut impl Write,
) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    // The same row lock as a first registration and the renewal.
    sqlx::query("SELECT value FROM server_config WHERE key = 'setup_complete' FOR UPDATE")
        .execute(&mut *tx)
        .await?;
    if !no_accounts(&mut tx).await? {
        drop(tx);
        let open = crate::db::get_config_value(db, "registration_policy")
            .await
            .is_ok_and(|v| v.as_str() == Some("open"));
        if open {
            tracing::info!(
                "Registration is open: anyone who reaches this server can create an account. \
                 An admin can change this in the admin panel's server settings (registration policy)."
            );
        }
        return Ok(false);
    }
    let (code, expires_at) = issue(&mut tx, key).await?;
    tx.commit().await?;
    // Only after the commit: a printed code was stored when it is printed; a
    // later start or kaiku-admin may have replaced it since.
    write_line(out, &code, expires_at);
    Ok(true)
}

/// The minute sweep's step: a new code when there is no account and no code.
///
/// While the server has no account and no valid code (the first account was
/// removed by the clean-up, every account was deleted, or the code expired),
/// make a new one and write its line to `out`, as at start. Serialized with a
/// first registration by the same row lock. Returns whether a code was made.
pub async fn ensure_code(db: &PgPool, key: &[u8; 32], out: &mut impl Write) -> sqlx::Result<bool> {
    let mut tx = db.begin().await?;
    sqlx::query("SELECT value FROM server_config WHERE key = 'setup_complete' FOR UPDATE")
        .execute(&mut *tx)
        .await?;
    if !no_accounts(&mut tx).await? {
        return Ok(false);
    }
    let value: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT value FROM server_config WHERE key = $1")
            .bind(CONFIG_KEY)
            .fetch_optional(&mut *tx)
            .await?;
    let valid = value
        .and_then(|v| serde_json::from_value::<Stored>(v).ok())
        .is_some_and(|stored| stored.expires_at > Utc::now());
    if valid {
        return Ok(false);
    }
    let (code, expires_at) = issue(&mut tx, key).await?;
    tx.commit().await?;
    // Only after the commit: a printed code was stored when it is printed; a
    // later start or kaiku-admin may have replaced it since.
    write_line(out, &code, expires_at);
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_codes_are_canonical_and_differ() {
        let a = SetupCode::random();
        let b = SetupCode::random();
        assert_eq!(a.0.len(), LEN);
        assert!(a.0.bytes().all(|c| ALPHABET.contains(&c)));
        assert_ne!(a.0, b.0);
    }

    #[test]
    fn display_groups_by_four_and_parses_back() {
        let code = SetupCode::random();
        let shown = code.display();
        assert_eq!(shown.len(), LEN + 4);
        assert_eq!(shown.split('-').count(), 5);
        assert_eq!(SetupCode::parse(&shown).unwrap().0, code.0);
        assert_eq!(
            SetupCode::parse(&format!(" {} ", shown.to_lowercase()))
                .unwrap()
                .0,
            code.0
        );
    }

    #[test]
    fn parse_refuses_what_cannot_be_a_code() {
        for bad in [
            "",
            "ABCD",
            "AAAA-BBBB-CCCC-DDDD-EEE0",
            "AAAA-BBBB-CCCC-DDDD-EEEEF",
            "ÄAAA-BBBB-CCCC-DDDD-EEEE",
        ] {
            assert!(SetupCode::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn debug_never_shows_the_code() {
        let code = SetupCode::random();
        assert_eq!(format!("{code:?}"), "[REDACTED]");
    }

    #[test]
    fn stored_matches_takes_only_the_stored_unexpired_code() {
        let key = [7; 32];
        let code = SetupCode::random();
        let typed = code.display().to_lowercase();
        let stored = |expires_at| {
            serde_json::to_value(Stored {
                hash: b64u_encode(&code.hash(&key)),
                expires_at,
            })
            .unwrap()
        };
        let valid = stored(Utc::now() + Duration::hours(1));
        assert!(stored_matches(Some(&valid), &key, Some(&typed)));
        assert!(!stored_matches(Some(&valid), &[8; 32], Some(&typed)));
        assert!(!stored_matches(Some(&valid), &key, None));
        assert!(!stored_matches(Some(&valid), &key, Some("not a code")));
        let other = SetupCode::random().display();
        assert!(!stored_matches(Some(&valid), &key, Some(&other)));
        let expired = stored(Utc::now() - Duration::minutes(1));
        assert!(!stored_matches(Some(&expired), &key, Some(&typed)));
        assert!(!stored_matches(
            Some(&serde_json::Value::Null),
            &key,
            Some(&typed)
        ));
        assert!(!stored_matches(None, &key, Some(&typed)));
    }

    #[test]
    fn hash_depends_on_the_key() {
        let code = SetupCode::random();
        assert_ne!(code.hash(&[1; 32]), code.hash(&[2; 32]));
    }
}
