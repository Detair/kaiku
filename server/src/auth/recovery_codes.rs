//! Recovery codes (spec B.1 "Recovery codes"; C27 `POST /auth/recovery-codes`).
//!
//! 10 single-use codes of 13 RFC 4648 base32 characters (65 bits from the
//! OS CSPRNG each), shown as `ABCDE-FGHIJ-KLM` and stored only as a keyed hash
//! ([`code_hash`]) with the `recovery_codes_generation` they belong to. A code
//! is random enough that a fast hash under the server key protects it, and
//! checking one is a single indexed lookup. Their only use is one factor of
//! an account request (or part 2 of the owner action rule); they never sign
//! anyone in.
//!
//! The hashes are bound to `AUTH_HMAC_KEY` (or, when it is unset, to the JWT
//! signing key it is derived from): another key ends every code.

use axum::extract::State;
use axum::Json;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::ctx::AuthCtx;
use super::error::AuthResult;
use super::middleware::AuthUser;
use super::step_up::{self, StepUpAction, StepUpTarget};
use super::types::{RecoveryCodesCountResponse, RecoveryCodesResponse};
use crate::api::AppState;
use crate::approvals::secrets::{keyed_hash, SecretPurpose};
use crate::security_events::{record, spawn_delivery, Actor, EventType, NewSecurityEvent};

/// Codes per set.
pub const CODE_COUNT: usize = 10;
/// Base32 characters per code (13 × 5 = 65 bits).
pub const CODE_CHARS: usize = 13;

/// RFC 4648 base32 alphabet.
const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";

/// One raw code: 13 characters, 5 bits each from the OS CSPRNG.
fn raw_code() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; CODE_CHARS];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes
        .iter()
        .map(|b| char::from(ALPHABET[usize::from(b & 0x1f)]))
        .collect()
}

/// `ABCDEFGHIJKLM` → `ABCDE-FGHIJ-KLM`.
fn display(raw: &str) -> String {
    format!("{}-{}-{}", &raw[..5], &raw[5..10], &raw[10..])
}

/// The stored form of a code: the keyed hash of the account id and the 13
/// canonical characters.
fn code_hash(key: &[u8; 32], user_id: Uuid, raw: &str) -> [u8; 32] {
    let mut input = Vec::with_capacity(16 + CODE_CHARS);
    input.extend_from_slice(user_id.as_bytes());
    input.extend_from_slice(raw.as_bytes());
    keyed_hash(key, SecretPurpose::RecoveryCode, &input)
}

/// The 13 canonical characters of a typed code, or `None` when it cannot be
/// one by its form.
fn canonical(code: &str) -> Option<String> {
    let raw = normalise(code);
    (raw.len() == CODE_CHARS && raw.bytes().all(|b| ALPHABET.contains(&b))).then_some(raw)
}

/// Whether `code` can be a code by its form (it says nothing about any
/// account).
#[must_use]
pub fn is_well_formed(code: &str) -> bool {
    canonical(code).is_some()
}

/// Generate a set for `user_id`: the display forms and their stored hashes.
#[must_use]
pub fn generate(key: &[u8; 32], user_id: Uuid) -> (Vec<String>, Vec<[u8; 32]>) {
    let mut shown = Vec::with_capacity(CODE_COUNT);
    let mut hashes = Vec::with_capacity(CODE_COUNT);
    while shown.len() < CODE_COUNT {
        let raw = raw_code();
        let d = display(&raw);
        if shown.contains(&d) {
            continue;
        }
        hashes.push(code_hash(key, user_id, &raw));
        shown.push(d);
    }
    (shown, hashes)
}

/// Replace the account's set with a new generation (B.7 rule 2) and
/// return the new codes once.
#[tracing::instrument(skip(conn, ctx))]
pub async fn replace_tx(
    conn: &mut PgConnection,
    ctx: &AuthCtx<'_>,
    user_id: Uuid,
) -> AuthResult<Vec<String>> {
    let (shown, hashes) = generate(ctx.hmac_key(), user_id);
    let generation =
        super::factors::replace_tx(conn, ctx, user_id, super::factors::Factor::RecoveryCodes)
            .await?;
    sqlx::query("DELETE FROM recovery_codes WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
    for hash in &hashes {
        sqlx::query(
            "INSERT INTO recovery_codes (id, user_id, generation, code_hash) VALUES ($1, $2, $3, $4)",
        )
        .bind(Uuid::new_v4())
        .bind(user_id)
        .bind(generation)
        .bind(hash.as_slice())
        .execute(&mut *conn)
        .await?;
    }
    Ok(shown)
}

/// Consume one unused code of the current generation; `false` if none
/// matches. Lower case, spaces and dashes are accepted. One statement, so a
/// code is consumed at most once.
#[tracing::instrument(skip(conn, key, code))]
pub async fn consume_tx(
    conn: &mut PgConnection,
    key: &[u8; 32],
    user_id: Uuid,
    code: &str,
) -> AuthResult<bool> {
    let Some(raw) = canonical(code) else {
        return Ok(false);
    };
    Ok(sqlx::query(
        "UPDATE recovery_codes rc SET used_at = NOW()
           FROM users u
          WHERE rc.user_id = $1 AND rc.code_hash = $2 AND rc.used_at IS NULL
            AND u.id = rc.user_id AND rc.generation = u.recovery_codes_generation",
    )
    .bind(user_id)
    .bind(code_hash(key, user_id, &raw).as_slice())
    .execute(&mut *conn)
    .await?
    .rows_affected()
        > 0)
}

/// The id and generation of the unused current-generation code `code`
/// matches, read without a lock.
///
/// A code that cannot be one by its form is
/// refused without a lookup, for every account alike; any other costs the
/// same one lookup, also for an account that has no codes or does not exist.
#[tracing::instrument(skip(pool, key, code))]
pub async fn find(
    pool: &PgPool,
    key: &[u8; 32],
    user_id: Uuid,
    code: &str,
) -> AuthResult<Option<(Uuid, i64)>> {
    let Some(raw) = canonical(code) else {
        return Ok(None);
    };
    Ok(sqlx::query_as(
        "SELECT rc.id, rc.generation FROM recovery_codes rc
           JOIN users u ON u.id = rc.user_id
          WHERE rc.user_id = $1 AND rc.generation = u.recovery_codes_generation
            AND rc.code_hash = $2 AND rc.used_at IS NULL",
    )
    .bind(user_id)
    .bind(code_hash(key, user_id, &raw).as_slice())
    .fetch_optional(pool)
    .await?)
}

/// Consume the code `id` found by [`find`] under the account lock: only
/// while it is unused and still of the current generation.
pub async fn consume_id_tx(
    conn: &mut PgConnection,
    user_id: Uuid,
    id: Uuid,
    generation: i64,
) -> sqlx::Result<bool> {
    Ok(sqlx::query(
        "UPDATE recovery_codes rc SET used_at = NOW()
          FROM users u
         WHERE rc.id = $1 AND rc.user_id = $2 AND u.id = rc.user_id AND rc.used_at IS NULL
           AND rc.generation = $3 AND u.recovery_codes_generation = $3",
    )
    .bind(id)
    .bind(user_id)
    .bind(generation)
    .execute(&mut *conn)
    .await?
    .rows_affected()
        == 1)
}

/// Unused codes of the current generation.
pub async fn left(pool: &PgPool, user_id: Uuid) -> sqlx::Result<i64> {
    left_conn(&mut *pool.acquire().await?, user_id).await
}

/// [`left`] on a connection (inside a transaction).
pub async fn left_conn(conn: &mut PgConnection, user_id: Uuid) -> sqlx::Result<i64> {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM recovery_codes rc JOIN users u ON u.id = rc.user_id
          WHERE rc.user_id = $1 AND rc.generation = u.recovery_codes_generation
            AND rc.used_at IS NULL",
    )
    .bind(user_id)
    .fetch_one(&mut *conn)
    .await
}

/// A new set from a full session with the step-up `recovery_codes.create`
/// (C27); event `recovery_codes_created`.
///
/// POST /auth/recovery-codes
#[utoipa::path(
    post,
    path = "/auth/recovery-codes",
    tag = "auth",
    responses(
        (status = 200, description = "New recovery codes (shown once)", body = RecoveryCodesResponse),
        (status = 403, description = "FULL_SESSION_REQUIRED, STEP_UP_REQUIRED or AUTHENTICATOR_TOO_NEW {allowed_at}"),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state, auth), fields(user_id = %auth.id))]
pub async fn create(
    State(state): State<AppState>,
    auth: AuthUser,
) -> AuthResult<Json<RecoveryCodesResponse>> {
    super::guards::require_full(&auth)?;
    let ctx = AuthCtx::from(&state);
    let mut tx = state.db.begin().await?;
    crate::approvals::transition::lock_accounts(&mut tx, &[auth.id]).await?;
    let grant = step_up::consume_tx(
        &mut tx,
        &auth,
        StepUpAction::RecoveryCodesCreate,
        &StepUpTarget::None,
    )
    .await?;
    super::strong::ensure_settled(
        &mut tx,
        auth.id,
        grant.by,
        None,
        state.config.account_request_delay_hours,
    )
    .await?;
    let codes = replace_tx(&mut tx, &ctx, auth.id).await?;
    let mut ev = NewSecurityEvent::new(
        auth.id,
        EventType::RecoveryCodesCreated,
        Actor::User(auth.id),
        serde_json::json!({}),
    );
    ev.session_id = auth.session_id;
    ev.authenticator = Some(grant.by);
    let event_id = record(&mut tx, ev).await?;
    // C28: the consumed grant's `step_up_action` (Flash r5).
    let action = step_up::record_action_tx(
        &mut tx,
        &auth,
        &grant,
        StepUpAction::RecoveryCodesCreate,
        "",
    )
    .await?;
    tx.commit().await?;
    spawn_delivery(&state, vec![event_id, action]);
    Ok(Json(RecoveryCodesResponse {
        recovery_codes: codes,
    }))
}

/// Unused recovery codes (any session, C27).
///
/// GET /auth/recovery-codes/count
#[utoipa::path(
    get,
    path = "/auth/recovery-codes/count",
    tag = "auth",
    responses((status = 200, description = "Unused codes", body = RecoveryCodesCountResponse)),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state, auth), fields(user_id = %auth.id))]
pub async fn count(
    State(state): State<AppState>,
    auth: AuthUser,
) -> AuthResult<Json<RecoveryCodesCountResponse>> {
    Ok(Json(RecoveryCodesCountResponse {
        left: left(&state.db, auth.id).await?,
    }))
}

/// Upper case without spaces and dashes.
#[must_use]
pub fn normalise(code: &str) -> String {
    code.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: [u8; 32] = [7; 32];

    #[test]
    fn generated_codes_have_65_bits_in_5_5_3_groups() {
        let user = Uuid::new_v4();
        let (codes, hashes) = generate(&KEY, user);
        assert_eq!(codes.len(), CODE_COUNT);
        assert_eq!(hashes.len(), CODE_COUNT);
        for (c, h) in codes.iter().zip(&hashes) {
            let raw: String = c.chars().filter(|ch| *ch != '-').collect();
            assert_eq!(raw.len(), CODE_CHARS, "{c}");
            assert_eq!(&c[5..6], "-");
            assert_eq!(&c[11..12], "-");
            assert!(raw
                .chars()
                .all(|ch| ch.is_ascii_uppercase() || ('2'..='7').contains(&ch)));
            assert_eq!(canonical(c).as_deref(), Some(raw.as_str()));
            assert_eq!(*h, code_hash(&KEY, user, &raw));
        }
    }

    #[test]
    fn the_stored_hash_depends_on_the_key_the_account_and_the_code() {
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let hash = code_hash(&KEY, a, "ABCDEFGHIJKLM");
        assert_eq!(hash, code_hash(&KEY, a, "ABCDEFGHIJKLM"));
        assert_ne!(hash, code_hash(&[8; 32], a, "ABCDEFGHIJKLM"));
        assert_ne!(hash, code_hash(&KEY, b, "ABCDEFGHIJKLM"));
        assert_ne!(hash, code_hash(&KEY, a, "ABCDEFGHIJKLN"));
    }

    #[test]
    fn only_thirteen_characters_of_the_alphabet_can_be_a_code() {
        for no in [
            "",
            "ABCDE-FGHIJ-KL",
            "ABCDE-FGHIJ-KLMN",
            "ABCDE-FGHIJ-KL0",
            "ABCDE-FGHIJ-KL1",
            "ABCDE-FGHIJ-KL\u{c4}",
        ] {
            assert_eq!(canonical(no), None, "{no}");
        }
        assert_eq!(
            canonical("abcde fghij kl7").as_deref(),
            Some("ABCDEFGHIJKL7")
        );
    }

    #[test]
    fn normalise_accepts_lower_case_spaces_and_dashes() {
        assert_eq!(normalise(" abcde-fghij klm "), "ABCDEFGHIJKLM");
        assert_eq!(normalise("ABCDEFGHIJKLM"), "ABCDEFGHIJKLM");
    }
}
