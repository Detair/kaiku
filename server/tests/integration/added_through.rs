//! Every key device and passkey records which of the account's own
//! authenticators let it in; a removal names what was added (or set) through
//! the removed one and revokes nothing because of it.
//!
//! Run with: `cargo test --test integration added_through`

use std::time::Duration;

use axum::http::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;
use vc_server::auth::passkeys::queries::PasskeyState;
use vc_server::auth::strong::AuthenticatorRef;
use vc_server::security_events::{record, Actor, EventType, NewSecurityEvent};

use super::enrollment_issuers::{call, type_code_on};
use super::enrollments::{claim_with, good, Phone};
use super::helpers::approvals::{device_session, KeyDeviceFixture};
use super::helpers::login::TEST_ORIGIN;
use super::helpers::migrations::{apply_from, apply_until};
use super::helpers::passkeys::{passkey_session, seed_passkey, SoftAuthenticator};
use super::helpers::{create_session_with_token, create_test_user, make_admin, TestApp};

const ADDED_BY_MIGRATION: i64 = 20_261_127_000_100;

// ============================================================================
// Helpers
// ============================================================================

/// A step-up grant, as `helpers::grant_step_up` gives it.
///
/// First every phone and passkey of the test counts as added 30 days earlier
/// (once per row, so the order of the creation times stays): one added a
/// moment ago may not act against an older one before the account request
/// delay has passed, and the stories in this file are not about that wait.
async fn grant_step_up(pool: &PgPool, sid: Uuid, action: &str, target: &str) {
    for sql in [
        "UPDATE approval_devices SET created_at = created_at - INTERVAL '30 days'
          WHERE created_at > NOW() - INTERVAL '30 days'",
        "UPDATE passkeys SET created_at = created_at - INTERVAL '30 days'
          WHERE created_at > NOW() - INTERVAL '30 days'",
    ] {
        sqlx::query(sql).execute(pool).await.expect("settle");
    }
    super::helpers::grant_step_up(pool, sid, action, target).await;
}

/// `(added_by_type, added_by_id)` of a key device or passkey row.
async fn parent(pool: &PgPool, table: &str, id: Uuid) -> (Option<String>, Option<Uuid>) {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT added_by_type, added_by_id FROM {table} WHERE id = $1"
    )))
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn state(pool: &PgPool, table: &str, id: Uuid) -> String {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT state FROM {table} WHERE id = $1"
    )))
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn session_live(pool: &PgPool, sid: Uuid) -> bool {
    sqlx::query_scalar("SELECT ended_at IS NULL FROM sessions WHERE id = $1")
        .bind(sid)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// The details of the removal event (`authenticator_removed` or
/// `key_invalidated`) recorded for authenticator `id`.
async fn removal_details(pool: &PgPool, id: Uuid) -> Value {
    // `through` (an entry's parent when it is not the removed one) is
    // checked by the tests that look at it (`removal_details_full`).
    let mut d = removal_details_full(pool, id).await;
    if let Some(items) = d.get_mut("added_through").and_then(Value::as_array_mut) {
        for i in items {
            if let Some(o) = i.as_object_mut() {
                o.remove("through");
            }
        }
    }
    d
}

/// [`removal_details`] with each entry's `through` kept.
async fn removal_details_full(pool: &PgPool, id: Uuid) -> Value {
    let rows: Vec<Value> = sqlx::query_scalar(
        "SELECT details FROM security_events
          WHERE authenticator_id = $1
            AND event_type IN ('authenticator_removed', 'key_invalidated')
          ORDER BY created_at, id",
    )
    .bind(id)
    .fetch_all(pool)
    .await
    .unwrap();
    assert_eq!(rows.len(), 1, "one removal event for {id}: {rows:?}");
    let mut d = rows.into_iter().next().unwrap();
    // Every named authenticator carries its creation time; the comparisons
    // below look at type, id and label (`created_at` is checked apart).
    for key in ["added_through", "maybe_added_through"] {
        if let Some(items) = d.get_mut(key).and_then(Value::as_array_mut) {
            for i in items {
                let at = i
                    .as_object_mut()
                    .and_then(|o| o.remove("created_at"))
                    .unwrap_or(Value::Null);
                assert!(
                    at.as_str()
                        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                        .is_some(),
                    "created_at of a named entry in {key}: {at}"
                );
            }
        }
    }
    d
}

/// The raw details of the removal event of `id` (with `created_at`).
async fn raw_removal_details(pool: &PgPool, id: Uuid) -> Value {
    sqlx::query_scalar(
        "SELECT details FROM security_events
          WHERE authenticator_id = $1
            AND event_type IN ('authenticator_removed', 'key_invalidated')",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// `[{type, id, label}]` for the expected names.
fn names(items: &[(&str, Uuid, &str)]) -> Value {
    Value::Array(
        items
            .iter()
            .map(|(t, id, label)| json!({"type": t, "id": id, "label": label}))
            .collect(),
    )
}

/// "Add a phone" from `issuer`'s key-device session (grant, issue, claim,
/// the issuer types the code). The new phone gets a device session of its
/// own, so it can act as a key device too.
async fn add_phone(app: &TestApp, issuer: &KeyDeviceFixture, label: &str) -> KeyDeviceFixture {
    grant_step_up(
        &app.pool,
        issuer.session_id.unwrap(),
        "enrollment.issue",
        "",
    )
    .await;
    let (s, issued) = call(
        app,
        Method::POST,
        "/auth/enrollments",
        &issuer.access_token,
        json!({}),
    )
    .await;
    assert_eq!(s, 201, "{issued}");
    claim_and_answer(app, issuer, &issued, label).await
}

async fn claim_and_answer(
    app: &TestApp,
    issuer: &KeyDeviceFixture,
    issued: &Value,
    label: &str,
) -> KeyDeviceFixture {
    let phone = Phone::new();
    let (s, claimed) = claim_with(
        app,
        issued["setup_token"].as_str().unwrap(),
        &phone,
        label,
        good(),
        "per_use",
    )
    .await;
    assert_eq!(s, 201, "{claimed}");
    let id = issued["enrollment_id"].as_str().unwrap();
    let (s, b) = type_code_on(app, issuer, id, claimed["code"].as_str().unwrap()).await;
    assert_eq!(s, 200, "{b}");
    fixture_of(app, issuer.user_id, phone).await
}

/// The active key device of `phone`'s install, with a device session.
async fn fixture_of(app: &TestApp, user: Uuid, phone: Phone) -> KeyDeviceFixture {
    let row_id: Uuid = sqlx::query_scalar(
        "SELECT id FROM approval_devices WHERE device_id = $1 AND state = 'active'",
    )
    .bind(phone.device_id)
    .fetch_one(&app.pool)
    .await
    .unwrap();
    let (sid, token) = device_session(&app.pool, &app.config, user, row_id).await;
    KeyDeviceFixture {
        user_id: user,
        device_id: phone.device_id,
        row_id,
        signing_key: phone.key,
        session_id: Some(sid),
        access_token: token,
    }
}

/// An active passkey (a real credential, origin not recorded, as for a
/// passkey from before the origin was recorded) and a full session signed
/// in with it.
async fn raw_passkey(app: &TestApp, user: Uuid, label: &str) -> (Uuid, Uuid, String) {
    let (_, row) = seed_passkey(app, user, PasskeyState::Active).await;
    sqlx::query(
        "UPDATE passkeys SET label = $2, added_by_type = NULL, added_by_id = NULL WHERE id = $1",
    )
    .bind(row.id)
    .bind(label)
    .execute(&app.pool)
    .await
    .unwrap();
    let (sid, token) = passkey_session(&app.pool, &app.config, user, row.id).await;
    (row.id, sid, token)
}

/// "Add a phone" from a full PC session signed in with a passkey: issued
/// with the passkey's step-up and confirmed by the PC with the code.
async fn add_phone_from_pc(app: &TestApp, user: Uuid, sid: Uuid, token: &str) -> KeyDeviceFixture {
    grant_step_up(&app.pool, sid, "enrollment.issue", "").await;
    let (s, issued) = call(app, Method::POST, "/auth/enrollments", token, json!({})).await;
    assert_eq!(s, 201, "{issued}");
    let phone = Phone::new();
    let (s, claimed) = claim_with(
        app,
        issued["setup_token"].as_str().unwrap(),
        &phone,
        "PC phone",
        good(),
        "per_use",
    )
    .await;
    assert_eq!(s, 201, "{claimed}");
    let id = issued["enrollment_id"].as_str().unwrap();
    let (s, b) = call(
        app,
        Method::POST,
        &format!("/auth/enrollments/{id}/confirm"),
        token,
        json!({"code": claimed["code"]}),
    )
    .await;
    assert_eq!((s, b["state"].as_str()), (200, Some("done")), "{b}");
    fixture_of(app, user, phone).await
}

/// Add a passkey from the full session `sid` with a `passkey.add` grant
/// produced by that session's authenticator → the new passkey's id.
async fn add_passkey(app: &TestApp, sid: Uuid, token: &str, label: &str) -> Uuid {
    use super::passkeys_step_up::post;
    grant_step_up(&app.pool, sid, "passkey.add", "").await;
    let (s, start) = post(
        app,
        "/auth/passkeys/register/start",
        Some(token),
        json!({ "label": label }),
    )
    .await;
    assert_eq!(s, 200, "{start}");
    let cred = SoftAuthenticator::new().register(TEST_ORIGIN, &start["options"]);
    let (s, b) = post(
        app,
        "/auth/passkeys/register/finish",
        Some(token),
        json!({"ceremony_id": start["ceremony_id"], "credential": cred}),
    )
    .await;
    assert_eq!(s, 201, "{b}");
    b["id"].as_str().unwrap().parse().unwrap()
}

/// Remove key device `target` from `actor`'s session (full + grant).
async fn remove_device(app: &TestApp, actor: &KeyDeviceFixture, target: Uuid) {
    grant_step_up(
        &app.pool,
        actor.session_id.unwrap(),
        "key_device.remove",
        &target.to_string(),
    )
    .await;
    let (s, b) = call(
        app,
        Method::DELETE,
        &format!("/api/approval-devices/{target}"),
        &actor.access_token,
        json!({}),
    )
    .await;
    assert!(s == 200 || s == 204, "{s} {b}");
}

/// An `authenticator_added` event for `a`, as an enrolment records it.
async fn added_event(pool: &PgPool, user: Uuid, a: AuthenticatorRef) -> Uuid {
    let mut conn = pool.acquire().await.unwrap();
    let mut ev = NewSecurityEvent::new(
        user,
        EventType::AuthenticatorAdded,
        Actor::User(user),
        json!({"type": a.as_str()}),
    );
    ev.authenticator = Some(a);
    record(&mut conn, ev).await.unwrap()
}

/// Mark a fixture row's origin as "none" (fixtures are inserted directly).
async fn origin_none(pool: &PgPool, table: &str, id: Uuid) {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE {table} SET added_by_type = 'none', added_by_id = NULL WHERE id = $1"
    )))
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
}

/// A key-device fixture whose origin is recorded as "none" (created like an
/// account's first phone).
async fn first_phone(app: &TestApp, user: Uuid) -> KeyDeviceFixture {
    let d = KeyDeviceFixture::insert(&app.pool, &app.config, user, "active").await;
    origin_none(&app.pool, "approval_devices", d.row_id).await;
    d
}

// ============================================================================
// Back-fill
// ============================================================================

#[sqlx::test(migrations = false)]
async fn added_by_backfill_from_enrolments(pool: PgPool) {
    apply_until(&pool, ADDED_BY_MIGRATION).await;
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, display_name, auth_method)
         VALUES ('backfill_u', 'Backfill', 'local') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let device = |label: &'static str, via: &'static str, enrollment: Option<Uuid>| {
        let pool = pool.clone();
        async move {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO approval_devices
                    (id, user_id, device_id, public_key, public_key_hash, uv_class, label, state,
                     enrolled_via, enrollment_id, activated_at)
                 VALUES ($1, $2, $3, '\\x00', $4, 'per_use', $5, 'active', $6, $7, NOW())",
            )
            .bind(id)
            .bind(user)
            .bind(Uuid::new_v4())
            .bind(vec![0u8; 32])
            .bind(label)
            .bind(via)
            .bind(enrollment)
            .execute(&pool)
            .await
            .unwrap();
            id
        }
    };
    let enrolment =
        |variant: &'static str, kind: &'static str, dev: Option<Uuid>, pk: Option<Uuid>| {
            let pool = pool.clone();
            async move {
                let id = Uuid::new_v4();
                let token = Uuid::new_v4().as_bytes().repeat(2);
                sqlx::query(
                "INSERT INTO enrollments (id, variant, subject_id, issuer_kind, issuer_session_id,
                     issuer_device_id, issuer_passkey_id, setup_token_hash, nonce, claimant_check,
                     state, created_at, expires_at, ended_at, done_at)
                 VALUES ($1, $2, $3, $4, CASE WHEN $4 IN ('key_device', 'session')
                         THEN gen_random_uuid() END, $5, $6, $7, $8, 'none', 'done', NOW(),
                         NOW() + INTERVAL '10 minutes', NOW(), NOW())",
            )
            .bind(id)
            .bind(variant)
            .bind(user)
            .bind(kind)
            .bind(dev)
            .bind(pk)
            .bind(token)
            .bind(vec![2u8; 32])
            .execute(&pool)
            .await
            .unwrap();
                id
            }
        };
    let passkey = |label: &'static str, enrollment: Option<Uuid>| {
        let pool = pool.clone();
        async move {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO passkeys (id, user_id, credential_id, credential, label, state,
                                       backup_eligible, backup_state, enrollment_id)
                 VALUES ($1, $2, $3, '{}'::jsonb, $4, 'active', false, false, $5)",
            )
            .bind(id)
            .bind(user)
            .bind(id.as_bytes().to_vec())
            .bind(label)
            .bind(enrollment)
            .execute(&pool)
            .await
            .unwrap();
            id
        }
    };

    let first = device("first", "admin", None).await;
    // Set-up rows gone, but the device's own row records a set-up that has
    // no parent: none.
    let by_registration = device("registration", "registration", None).await;
    let by_request = device("request", "request", Some(Uuid::new_v4())).await;
    let by_cli = device("cli gone", "cli", None).await;
    let pc_key = passkey("pc", None).await;
    // An own set-up issued by a phone, still stored.
    let e_dev = enrolment("own", "key_device", Some(first), None).await;
    let by_phone = device("by phone", "own", Some(e_dev)).await;
    // An own set-up issued by a PC session (the passkey's step-up).
    let e_pc = enrolment("own", "session", None, Some(pc_key)).await;
    let by_pc = device("by pc", "own", Some(e_pc)).await;
    // A browser passkey of an own set-up from a phone.
    let e_link = enrolment("own", "key_device", Some(first), None).await;
    let link_pk = passkey("link", Some(e_link)).await;
    // Admin and CLI set-ups still stored: no parent.
    let e_admin = enrolment("admin", "key_device", Some(first), None).await;
    let admin_dev = device("admin", "admin", Some(e_admin)).await;
    let e_cli = enrolment("cli", "cli", None, None).await;
    let cli_dev = device("cli", "cli", Some(e_cli)).await;
    // Set-up row gone (30-day cleanup): unknown.
    let gone_dev = device("gone", "own", Some(Uuid::new_v4())).await;
    let gone_pk = passkey("gone", None).await;
    // Another account's set-up never names this account's parent.
    let other: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, display_name, auth_method)
         VALUES ('backfill_o', 'Other', 'local') RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let e_foreign = enrolment("own", "key_device", Some(first), None).await;
    sqlx::query("UPDATE enrollments SET subject_id = $2 WHERE id = $1")
        .bind(e_foreign)
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    let foreign = device("foreign", "own", Some(e_foreign)).await;
    // Replacements: an old key revoked in the transaction that created the
    // new key of the same install (equal times, reason of a replacement) is
    // recorded; an old key revoked at another time, or another install, is
    // not.
    let raw_key = |install: Uuid,
                   state: &'static str,
                   via: &'static str,
                   at: &'static str,
                   reason: Option<&'static str>| {
        let pool = pool.clone();
        async move {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO approval_devices
                    (id, user_id, device_id, public_key, public_key_hash, uv_class, label, state,
                     enrolled_via, created_at, activated_at, revoked_at, revoke_reason)
                 VALUES ($1, $2, $3, '\\x00', $4, 'per_use', 'k', $5, $6,
                         $7::timestamptz - INTERVAL '1 day', $7::timestamptz - INTERVAL '1 day',
                         CASE WHEN $5 = 'revoked' THEN $7::timestamptz END, $8)",
            )
            .bind(id)
            .bind(user)
            .bind(install)
            .bind(vec![0u8; 32])
            .bind(state)
            .bind(via)
            .bind(at)
            .bind(reason)
            .execute(&pool)
            .await
            .unwrap();
            id
        }
    };
    let install = Uuid::new_v4();
    let replaced = raw_key(
        install,
        "revoked",
        "own",
        "2026-10-01T10:00:00Z",
        Some("owner"),
    )
    .await;
    let replacing = raw_key(install, "active", "own", "2026-10-02T10:00:00Z", None).await;
    sqlx::query("UPDATE approval_devices SET created_at = '2026-10-01T10:00:00Z' WHERE id = $1")
        .bind(replacing)
        .execute(&pool)
        .await
        .unwrap();
    let other_install = Uuid::new_v4();
    let retired = raw_key(
        other_install,
        "revoked",
        "own",
        "2026-10-01T09:00:00Z",
        Some("owner"),
    )
    .await;
    let later = raw_key(other_install, "active", "own", "2026-10-03T10:00:00Z", None).await;
    // Same time, but: another revoke reason; another account; another
    // install. None is a replacement.
    const T: &str = "2026-10-05T10:00:00Z";
    let at_t = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query("UPDATE approval_devices SET created_at = $2::timestamptz WHERE id = $1")
                .bind(id)
                .bind(T)
                .execute(&pool)
                .await
                .unwrap();
        }
    };
    let i3 = Uuid::new_v4();
    let old_reason = raw_key(i3, "revoked", "own", T, Some("admin")).await;
    let new_reason = raw_key(i3, "active", "own", T, None).await;
    at_t(new_reason).await;
    let i4 = Uuid::new_v4();
    let foreign_old = raw_key(i4, "revoked", "own", T, Some("owner")).await;
    sqlx::query("UPDATE approval_devices SET user_id = $2 WHERE id = $1")
        .bind(foreign_old)
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();
    let new_account = raw_key(i4, "active", "own", T, None).await;
    at_t(new_account).await;
    let old_install = raw_key(Uuid::new_v4(), "revoked", "own", T, Some("owner")).await;
    let new_install = raw_key(Uuid::new_v4(), "active", "own", T, None).await;
    at_t(new_install).await;

    apply_from(&pool, ADDED_BY_MIGRATION).await;

    let replaces = |id: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<Uuid>>(
                "SELECT replaces_id FROM approval_devices WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    assert_eq!(replaces(replacing).await, Some(replaced));
    assert_eq!(replaces(later).await, None, "revoked at another time");
    assert_eq!(replaces(retired).await, None);
    assert_eq!(replaces(replaced).await, None);
    assert_eq!(replaces(new_reason).await, None, "another revoke reason");
    assert_eq!(replaces(new_account).await, None, "another account");
    assert_eq!(replaces(new_install).await, None, "another install");

    let d = "approval_devices";
    assert_eq!(
        parent(&pool, d, by_phone).await,
        (Some("key_device".into()), Some(first))
    );
    assert_eq!(
        parent(&pool, d, by_pc).await,
        (Some("passkey".into()), Some(pc_key))
    );
    assert_eq!(
        parent(&pool, "passkeys", link_pk).await,
        (Some("key_device".into()), Some(first))
    );
    assert_eq!(
        parent(&pool, d, admin_dev).await,
        (Some("none".into()), None)
    );
    assert_eq!(parent(&pool, d, cli_dev).await, (Some("none".into()), None));
    assert_eq!(parent(&pool, d, gone_dev).await, (None, None));
    assert_eq!(parent(&pool, d, first).await, (Some("none".into()), None));
    for id in [by_registration, by_request, by_cli] {
        assert_eq!(parent(&pool, d, id).await, (Some("none".into()), None));
    }
    // What stays unknown: the own set-up whose row is gone, the device whose
    // set-up row belongs to another account, and passkeys without a set-up
    // row (their row does not record how they came in).
    let unknown: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM approval_devices WHERE user_id = $1 AND added_by_type IS NULL
         UNION ALL
         SELECT id FROM passkeys WHERE user_id = $1 AND added_by_type IS NULL
         ORDER BY 1",
    )
    .bind(user)
    .fetch_all(&pool)
    .await
    .unwrap();
    let mut want = vec![
        gone_dev,
        foreign,
        gone_pk,
        pc_key,
        replaced,
        replacing,
        retired,
        later,
        old_reason,
        new_reason,
        new_account,
        old_install,
        new_install,
    ];
    want.sort();
    assert_eq!(unknown, want);
    assert_eq!(parent(&pool, "passkeys", gone_pk).await, (None, None));
    assert_eq!(parent(&pool, "passkeys", pc_key).await, (None, None));
    assert_eq!(parent(&pool, d, foreign).await, (None, None));
}

// ============================================================================
// Recorded at creation
// ============================================================================

#[sqlx::test]
async fn own_enrolment_records_parent(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let a = first_phone(&app, user).await;
    // From a phone: the phone.
    let b = add_phone(&app, &a, "Pixel 9").await;
    assert_eq!(
        parent(&pool, "approval_devices", b.row_id).await,
        (Some("key_device".into()), Some(a.row_id))
    );
    // From a PC signed in with a passkey, confirmed by the PC: the passkey
    // whose step-up issued it.
    let (pk, sid, token) = raw_passkey(&app, user, "Laptop").await;
    let c = add_phone_from_pc(&app, user, sid, &token).await;
    assert_eq!(
        parent(&pool, "approval_devices", c.row_id).await,
        (Some("passkey".into()), Some(pk))
    );
}

#[sqlx::test]
async fn passkey_registered_with_device_grant_records_parent(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let a = first_phone(&app, user).await;
    let pk = add_passkey(&app, a.session_id.unwrap(), &a.access_token, "Desk").await;
    assert_eq!(
        parent(&pool, "passkeys", pk).await,
        (Some("key_device".into()), Some(a.row_id))
    );
    // And a passkey's step-up in its own session: that passkey.
    let (sid, token) = passkey_session(&pool, &app.config, user, pk).await;
    let pk2 = add_passkey(&app, sid, &token, "Desk 2").await;
    assert_eq!(
        parent(&pool, "passkeys", pk2).await,
        (Some("passkey".into()), Some(pk))
    );
}

/// `text` without SQL comments, in lower case and with single spaces (also
/// across lines). `--` removes the rest of its line. `/* … */` is removed
/// only as a comment inside one SQL literal: its `*/` must come before the
/// next `"`; otherwise (a route pattern like `/api/x/*` in a doc comment)
/// the two characters stay text and the scan goes on after them.
fn normalised(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let line = rest.find("--");
        let block = rest.find("/*");
        match (line, block) {
            (Some(l), b) if b.is_none_or(|b| l < b) => {
                out.push_str(&rest[..l]);
                rest = rest[l..].find('\n').map_or("", |e| &rest[l + e..]);
            }
            (_, Some(b)) => {
                let after = &rest[b + 2..];
                let close = after.find("*/");
                let quote = after.find('"');
                match close {
                    Some(c) if quote.is_none_or(|q| c < q) => {
                        out.push_str(&rest[..b]);
                        out.push(' ');
                        rest = &after[c + 2..];
                    }
                    _ => {
                        out.push_str(&rest[..b + 2]);
                        rest = after;
                    }
                }
            }
            _ => {
                out.push_str(rest);
                break;
            }
        }
    }
    plain(&out)
}

/// `text` in lower case and with single spaces, nothing removed.
fn plain(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// [`creating_statements`] of a source text, comments removed.
fn scanned(text: &str) -> Vec<(&'static str, String, bool)> {
    creating_statements(&normalised(text))
}

/// The statements in `text` (lower case, single spaces) that create an
/// `approval_devices` or `passkeys` row (also schema-qualified), each with
/// whether `added_by_type` is in its column list. A statement runs to the
/// end of its string literal; one without a column list names nothing.
fn creating_statements(text: &str) -> Vec<(&'static str, String, bool)> {
    let mut found = Vec::new();
    for table in ["approval_devices", "passkeys"] {
        for needle in [
            format!("insert into {table}"),
            format!("insert into public.{table}"),
        ] {
            let mut rest = text;
            while let Some(at) = rest.find(&needle) {
                let stmt = &rest[at..];
                let after = &stmt[needle.len()..];
                rest = after;
                // Another table whose name starts with this one.
                if after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_') {
                    continue;
                }
                let end = after.find('"').unwrap_or(after.len());
                let body = after[..end].trim_start();
                let names_origin = body.strip_prefix('(').is_some_and(|cols| {
                    cols.split(')')
                        .next()
                        .is_some_and(|cols| cols.split(',').any(|c| c.trim() == "added_by_type"))
                });
                found.push((table, stmt[..needle.len() + end].to_string(), names_origin));
            }
        }
    }
    found
}

/// The scan reads the column list: an origin only returned does not count,
/// a schema-qualified table is found too, and SQL comments change nothing.
#[test]
fn creating_statements_read_the_column_list() {
    let cases = [
        (
            "insert into passkeys (id, user_id) values ($1, $2) returning id, added_by_type\"",
            "passkeys",
            false,
        ),
        (
            "insert into public.approval_devices (id, user_id) select $1, $2\"",
            "approval_devices",
            false,
        ),
        (
            "insert into passkeys (id, added_by_type, added_by_id) values ($1, $2, $3)\"",
            "passkeys",
            true,
        ),
        (
            "INSERT /* a note */ INTO passkeys (id, user_id) VALUES ($1, $2)\"",
            "passkeys",
            false,
        ),
        (
            "INSERT INTO approval_devices -- a note\n (id, added_by_type) VALUES ($1, $2)\"",
            "approval_devices",
            true,
        ),
        (
            "INSERT INTO passkeys (id, /* where from: */ added_by_type) VALUES ($1, $2)\"",
            "passkeys",
            true,
        ),
        (
            "/// `POST /api/things/*` adds a thing.\nfn add() { q(\"INSERT INTO passkeys \
             (id, user_id) VALUES ($1, $2)\"); }\n",
            "passkeys",
            false,
        ),
        (
            "/// `POST /api/things/*` adds a thing.\nfn add() { q(\"INSERT INTO passkeys \
             (id, user_id) VALUES ($1, $2)\"); }\n/// Ends with */ here.\n",
            "passkeys",
            false,
        ),
    ];
    // `--` on the last line, without a newline, removes only that line.
    assert_eq!(
        normalised("first line\nsecond -- note"),
        "first line second"
    );
    for (text, table, names_origin) in cases {
        let found = scanned(text);
        assert_eq!(found.len(), 1, "{text}: {found:?}");
        assert_eq!((found[0].0, found[0].2), (table, names_origin), "{text}");
    }
}

/// Every way a key device or passkey comes to exist records where it came
/// from. Two parts: every statement in the server that creates such a row
/// writes `added_by_type`, and every way in, driven through its route or
/// core function, leaves a non-NULL origin with the right parent.
#[sqlx::test]
async fn every_enrolled_authenticator_has_a_parent(pool: PgPool) {
    // 1. Every INSERT into the two tables names the origin.
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut stack = vec![src];
    let mut sites: Vec<String> = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            // The part from a file's first `#[cfg(test)]` on is checked
            // too, but only the statements before it count for the floor.
            let raw = std::fs::read_to_string(&path).unwrap();
            let (production, tests) = raw.split_at(raw.find("#[cfg(test)]").unwrap_or(raw.len()));
            // No insert in the source tree has a comment inside, so the
            // comment-aware scan must find exactly the statements a plain
            // scan finds: removing comments must never hide part of a file.
            assert_eq!(
                scanned(&raw).len(),
                creating_statements(&plain(&raw)).len(),
                "{}: the comment-aware scan lost statements",
                path.display()
            );
            for (part, counts) in [(production, true), (tests, false)] {
                for (table, stmt, names_origin) in scanned(part) {
                    assert!(
                        names_origin,
                        "{} creates a {table} row without its origin: {stmt}",
                        path.display()
                    );
                    if counts {
                        sites.push(format!("{}: {table}", path.display()));
                    }
                }
            }
        }
    }
    // Today: the key-device insert of a finished set-up and the passkey
    // insert of a registration.
    assert!(
        sites.len() >= 2,
        "found {} creating statements: {sites:?}",
        sites.len()
    );

    // 2. Every way in.
    let app = TestApp::with_passkeys(pool.clone()).await;
    let ctx = vc_server::auth::ctx::AuthCtx::from(&app.state);
    let (user, _) = create_test_user(&pool).await;
    let a = first_phone(&app, user).await;
    let fixtures: Vec<Uuid> = vec![a.row_id];
    // own, from a phone (key device).
    let own_phone = add_phone(&app, &a, "own phone").await;
    // own, from a PC (key device, confirmed by the PC).
    let (pc_pk, pc_sid, pc_token) = raw_passkey(&app, user, "PC").await;
    origin_none(&pool, "passkeys", pc_pk).await;
    let own_pc = add_phone_from_pc(&app, user, pc_sid, &pc_token).await;
    // own, a browser passkey on a phone's setup link.
    grant_step_up(&pool, a.session_id.unwrap(), "enrollment.issue", "").await;
    let (_, issued) = call(
        &app,
        Method::POST,
        "/auth/enrollments",
        &a.access_token,
        json!({}),
    )
    .await;
    let link_pk = browser_passkey(&app, &a, &issued).await;
    // A passkey added in a full session (step-up).
    let stepup_pk = add_passkey(&app, a.session_id.unwrap(), &a.access_token, "step-up").await;
    // Re-enrolment of the same install (own_phone's install, issued by a).
    grant_step_up(&pool, a.session_id.unwrap(), "enrollment.issue", "").await;
    let (_, issued) = call(
        &app,
        Method::POST,
        "/auth/enrollments",
        &a.access_token,
        json!({}),
    )
    .await;
    let again = Phone {
        key: own_phone.signing_key.clone(),
        device_id: own_phone.device_id,
    };
    let (s, claimed) = claim_with(
        &app,
        issued["setup_token"].as_str().unwrap(),
        &again,
        "again",
        good(),
        "per_use",
    )
    .await;
    assert_eq!(s, 201, "{claimed}");
    let id = issued["enrollment_id"].as_str().unwrap();
    let (s, b) = type_code_on(&app, &a, id, claimed["code"].as_str().unwrap()).await;
    assert_eq!(s, 200, "{b}");
    let reenrolled = fixture_of(&app, user, again).await;
    // The command line.
    let cli_phone = {
        use vc_server::approvals::context::ClaimantCheck;
        use vc_server::approvals::enrollments::{
            confirm_tx, issue_tx, Confirmer, EnrollmentVariant, IssueParams, Issuer,
        };
        let mut tx = pool.begin().await.unwrap();
        let issued = issue_tx(
            &mut tx,
            &ctx,
            IssueParams {
                variant: EnrollmentVariant::Cli,
                subject_id: user,
                issuer: Issuer::Cli,
                claimant: ClaimantCheck::None,
                claimant_note: None,
                lost_device_ids: Vec::new(),
            },
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        let phone = Phone::new();
        let (s, claimed) =
            claim_with(&app, &issued.setup_token, &phone, "cli", good(), "per_use").await;
        assert_eq!(s, 201, "{claimed}");
        let mut tx = pool.begin().await.unwrap();
        confirm_tx(
            &mut tx,
            &ctx,
            issued.enrollment_id,
            Confirmer::Cli,
            claimed["code"].as_str().unwrap().as_bytes(),
        )
        .await
        .unwrap();
        tx.commit().await.unwrap();
        fixture_of(&app, user, phone).await
    };
    // An administrator's set-up of a new account (active at once).
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let adev = first_phone(&app, admin).await;
    let (newbie, _) = create_test_user(&pool).await;
    super::helpers::make_new_account(&pool, newbie).await;
    grant_step_up(
        &pool,
        adev.session_id.unwrap(),
        "admin.enrollment.issue",
        &newbie.to_string(),
    )
    .await;
    let (s, issued) = call(
        &app,
        Method::POST,
        &format!("/api/admin/users/{newbie}/enrollments"),
        &adev.access_token,
        json!({"mode": "setup", "claimant_check": {"method": "in_person", "note": "at home"}}),
    )
    .await;
    assert_eq!(s, 201, "{issued}");
    let admin_phone = claim_and_answer(&app, &adev, &issued, "admin set-up").await;
    // An administrator's set-up of an existing account (pending, starts a
    // request): a browser passkey this time.
    let (existing, _) = create_test_user(&pool).await;
    sqlx::query("UPDATE users SET first_activity_at = NOW() - INTERVAL '1 day' WHERE id = $1")
        .bind(existing)
        .execute(&pool)
        .await
        .unwrap();
    let _own_key = first_phone(&app, existing).await;
    grant_step_up(
        &pool,
        adev.session_id.unwrap(),
        "admin.enrollment.issue",
        &existing.to_string(),
    )
    .await;
    let (s, issued) = call(
        &app,
        Method::POST,
        &format!("/api/admin/users/{existing}/enrollments"),
        &adev.access_token,
        json!({"mode": "setup", "claimant_check": {"method": "in_person", "note": "at home"}}),
    )
    .await;
    assert_eq!(s, 201, "{issued}");
    let admin_pk = browser_passkey(&app, &adev, &issued).await;

    let expect = [
        (
            "approval_devices",
            own_phone.row_id,
            Some("key_device"),
            Some(a.row_id),
        ),
        (
            "approval_devices",
            own_pc.row_id,
            Some("passkey"),
            Some(pc_pk),
        ),
        ("passkeys", link_pk, Some("key_device"), Some(a.row_id)),
        ("passkeys", stepup_pk, Some("key_device"), Some(a.row_id)),
        (
            "approval_devices",
            reenrolled.row_id,
            Some("key_device"),
            Some(a.row_id),
        ),
        ("approval_devices", cli_phone.row_id, Some("none"), None),
        ("approval_devices", admin_phone.row_id, Some("none"), None),
        ("passkeys", admin_pk, Some("none"), None),
    ];
    for (table, id, kind, parent_id) in expect {
        assert_eq!(
            parent(&pool, table, id).await,
            (kind.map(str::to_string), parent_id),
            "{table} {id}"
        );
    }
    // Nothing these ways created is left unknown.
    let unknown: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM approval_devices WHERE added_by_type IS NULL AND NOT (id = ANY($1))
         UNION ALL
         SELECT id FROM passkeys WHERE added_by_type IS NULL AND NOT (id = ANY($1))",
    )
    .bind(&fixtures)
    .fetch_all(&pool)
    .await
    .unwrap();
    // The other accounts' fixtures were marked "none"; fixture `a` too.
    assert!(unknown.is_empty(), "unknown origin: {unknown:?}");
}

/// A browser registers a passkey on the setup link `issued`; `issuer` types
/// the code → the passkey row id.
async fn browser_passkey(app: &TestApp, issuer: &KeyDeviceFixture, issued: &Value) -> Uuid {
    use super::enrollment_issuers::browser;
    let token = issued["setup_token"].as_str().unwrap();
    let (s, start, _) = browser(
        app,
        "/auth/enrollments/passkey/start",
        None,
        json!({"setup_token": token}),
    )
    .await;
    assert_eq!(s, 200, "{start}");
    let credential = SoftAuthenticator::new().register(TEST_ORIGIN, &start["options"]);
    let (s, claimed, _) = browser(
        app,
        "/auth/enrollments/passkey/finish",
        None,
        json!({"setup_token": token, "ceremony_id": start["ceremony_id"],
               "credential": credential, "label": "Browser"}),
    )
    .await;
    assert_eq!(s, 201, "{claimed}");
    let id = claimed["enrollment_id"].as_str().unwrap();
    let (s, b) = type_code_on(app, issuer, id, claimed["code"].as_str().unwrap()).await;
    assert_eq!(s, 200, "{b}");
    sqlx::query_scalar("SELECT id FROM passkeys WHERE enrollment_id = $1::uuid")
        .bind(id)
        .fetch_one(&app.pool)
        .await
        .unwrap()
}

// ============================================================================
// Named on removal, never revoked
// ============================================================================

/// "Sign out and remove this phone": the phone it added stays, signed in,
/// and the notice names it.
#[sqlx::test]
async fn self_removal_keeps_child(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let a = first_phone(&app, user).await;
    let b = add_phone(&app, &a, "Pixel 9").await;
    remove_device(&app, &a, a.row_id).await;
    assert_eq!(state(&pool, "approval_devices", a.row_id).await, "revoked");
    assert_eq!(state(&pool, "approval_devices", b.row_id).await, "active");
    assert!(session_live(&pool, b.session_id.unwrap()).await);
    let d = removal_details(&pool, a.row_id).await;
    assert_eq!(
        d["added_through"],
        names(&[("key_device", b.row_id, "Pixel 9")]),
        "{d}"
    );
}

/// The same install set up again: the old key's removal names what it had
/// added, which stays.
#[sqlx::test]
async fn reenrolment_keeps_child(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Phone A").await;
    let b = add_phone(&app, &a, "Phone B").await;
    // `o` sets up `a`'s install again.
    grant_step_up(&pool, o.session_id.unwrap(), "enrollment.issue", "").await;
    let (_, issued) = call(
        &app,
        Method::POST,
        "/auth/enrollments",
        &o.access_token,
        json!({}),
    )
    .await;
    let again = Phone {
        key: a.signing_key.clone(),
        device_id: a.device_id,
    };
    let (s, claimed) = claim_with(
        &app,
        issued["setup_token"].as_str().unwrap(),
        &again,
        "Phone A",
        good(),
        "per_use",
    )
    .await;
    assert_eq!(s, 201, "{claimed}");
    let id = issued["enrollment_id"].as_str().unwrap();
    let (s, r) = type_code_on(&app, &o, id, claimed["code"].as_str().unwrap()).await;
    assert_eq!(s, 200, "{r}");
    assert_eq!(state(&pool, "approval_devices", a.row_id).await, "revoked");
    assert_eq!(state(&pool, "approval_devices", b.row_id).await, "active");
    assert!(session_live(&pool, b.session_id.unwrap()).await);
    let d = removal_details(&pool, a.row_id).await;
    assert_eq!(
        d["added_through"],
        names(&[("key_device", b.row_id, "Phone B")]),
        "{d}"
    );
}

/// The whole tree below the removed one, each once, in creation order with
/// type, id and label; a revoked one in between is walked through but not
/// named.
#[sqlx::test]
async fn details_added_through_lists_labels(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Phone A").await;
    let b = add_phone(&app, &a, "Phone B").await;
    let c = add_phone(&app, &b, "Phone C").await;
    let p = add_passkey(&app, c.session_id.unwrap(), &c.access_token, "Laptop C").await;
    // B is removed first: its notice names C and the passkey.
    remove_device(&app, &o, b.row_id).await;
    let d = removal_details(&pool, b.row_id).await;
    assert_eq!(
        d["added_through"],
        names(&[
            ("key_device", c.row_id, "Phone C"),
            ("passkey", p, "Laptop C")
        ]),
        "{d}"
    );
    // A's removal: B is already revoked, what came through it is still
    // named.
    remove_device(&app, &o, a.row_id).await;
    let d = removal_details(&pool, a.row_id).await;
    assert_eq!(
        d["added_through"],
        names(&[
            ("key_device", c.row_id, "Phone C"),
            ("passkey", p, "Laptop C")
        ]),
        "{d}"
    );
    assert_eq!(d["type"], "key_device");
    assert_eq!(d["by"], "self");
    assert!(d["ended_sessions"].is_number(), "{d}");
    // Nothing was revoked with them.
    assert_eq!(state(&pool, "approval_devices", c.row_id).await, "active");
    assert_eq!(state(&pool, "passkeys", p).await, "active");
    assert!(session_live(&pool, c.session_id.unwrap()).await);
}

/// A → B → C → D: removing A names B, C and D, each once; wrong data with a
/// cycle (A recorded as added through D) does not loop.
#[sqlx::test]
async fn chain_is_followed_once_even_with_a_cycle(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "A").await;
    let b = add_phone(&app, &a, "B").await;
    let c = add_phone(&app, &b, "C").await;
    let dd = add_phone(&app, &c, "D").await;
    sqlx::query(
        "UPDATE approval_devices SET added_by_type = 'key_device', added_by_id = $2 WHERE id = $1",
    )
    .bind(a.row_id)
    .bind(dd.row_id)
    .execute(&pool)
    .await
    .unwrap();
    let removal = tokio::time::timeout(Duration::from_secs(20), remove_device(&app, &o, a.row_id));
    removal.await.expect("the removal finishes");
    let d = removal_details(&pool, a.row_id).await;
    assert_eq!(
        d["added_through"],
        names(&[
            ("key_device", b.row_id, "B"),
            ("key_device", c.row_id, "C"),
            ("key_device", dd.row_id, "D"),
        ]),
        "{d}"
    );
    // Nothing to name: the key is absent (not an empty list).
    let e = add_phone(&app, &o, "E").await;
    remove_device(&app, &o, e.row_id).await;
    let d = removal_details(&pool, e.row_id).await;
    assert!(d.get("added_through").is_none(), "{d}");
    assert!(d.get("maybe_added_through").is_none(), "{d}");
}

/// The walk costs the size of the tree: naming the root of a 10 000-long
/// chain (every phone set up through the one before, all but the last
/// removed since) names the last one, the fastest of three calls well
/// within a second and a half, before and after the statistics are updated.
#[sqlx::test]
async fn a_long_chain_is_walked_in_linear_time(pool: PgPool) {
    const N: i32 = 10_000;
    let (user, _) = create_test_user(&pool).await;
    // Row i has an id hashed from salt and i and was added through row i - 1.
    let salt = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO approval_devices
            (id, user_id, device_id, public_key, public_key_hash, uv_class, label, state,
             enrolled_via, activated_at, revoked_at, revoke_reason, added_by_type, added_by_id,
             created_at)
         SELECT encode(substr(sha256(($3 || i)::bytea), 1, 16), 'hex')::uuid, $1, gen_random_uuid(), '\\x01'::bytea,
                sha256(($3 || i)::bytea), 'per_use', 'Phone ' || i,
                CASE WHEN i IN (0, $2 - 1) THEN 'active' ELSE 'revoked' END,
                CASE WHEN i = 0 THEN 'cli' ELSE 'own' END, NOW(),
                CASE WHEN i IN (0, $2 - 1) THEN NULL ELSE NOW() END,
                CASE WHEN i IN (0, $2 - 1) THEN NULL ELSE 'owner' END,
                CASE WHEN i = 0 THEN 'none' ELSE 'key_device' END,
                CASE WHEN i = 0 THEN NULL ELSE encode(substr(sha256(($3 || (i - 1))::bytea), 1, 16), 'hex')::uuid END,
                NOW() - INTERVAL '1 day' + i * INTERVAL '1 millisecond'
           FROM generate_series(0, $2 - 1) i",
    )
    .bind(user)
    .bind(N)
    .bind(&salt)
    .execute(&pool)
    .await
    .unwrap();
    let id = |i: i32| {
        let pool = pool.clone();
        let salt = salt.clone();
        async move {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT encode(substr(sha256(($1 || $2)::bytea), 1, 16), 'hex')::uuid",
            )
            .bind(salt)
            .bind(i)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let (root, last, before_last) = (id(0).await, id(N - 1).await, id(N - 2).await);
    // Before and after the table statistics know the new rows (the planner's
    // row estimates differ; the cost must not depend on them).
    for analyzed in [false, true] {
        if analyzed {
            sqlx::query("ANALYZE approval_devices")
                .execute(&pool)
                .await
                .unwrap();
        }
        // The fastest of three calls counts (one stalled call on a busy
        // machine fails nothing); each result is checked.
        let mut conn = pool.acquire().await.unwrap();
        let mut times = Vec::new();
        for _ in 0..3 {
            let started = std::time::Instant::now();
            let named = vc_server::auth::added_by::named_by_removal(
                &mut conn,
                user,
                AuthenticatorRef::key_device(root),
            )
            .await
            .unwrap();
            times.push(started.elapsed());
            let ids: Vec<Uuid> = named.added_through.iter().map(|n| n.id).collect();
            assert_eq!(ids, vec![last]);
            assert_eq!(
                named.added_through[0].through.as_ref().map(|t| t.id),
                Some(before_last)
            );
        }
        let took = times.iter().min().copied().unwrap();
        assert!(
            took < Duration::from_millis(1500),
            "analyzed: {analyzed}, fastest of {times:?}"
        );
    }
}

/// A wide tree costs no more: naming a phone that set up 10 000 phones
/// through itself (all but the last removed since) names the last one,
/// the fastest of three calls well within a second and a half, also once
/// the table statistics show that almost every row has the same parent.
#[sqlx::test]
async fn a_wide_tree_is_walked_in_linear_time(pool: PgPool) {
    const N: i32 = 10_000;
    let (user, _) = create_test_user(&pool).await;
    // Row i has an id hashed from salt and i; rows 1.. were added through row 0.
    let salt = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO approval_devices
            (id, user_id, device_id, public_key, public_key_hash, uv_class, label, state,
             enrolled_via, activated_at, revoked_at, revoke_reason, added_by_type, added_by_id,
             created_at)
         SELECT encode(substr(sha256(($3 || i)::bytea), 1, 16), 'hex')::uuid, $1, gen_random_uuid(), '\\x01'::bytea,
                sha256(($3 || i)::bytea), 'per_use', 'Phone ' || i,
                CASE WHEN i IN (0, $2 - 1) THEN 'active' ELSE 'revoked' END,
                CASE WHEN i = 0 THEN 'cli' ELSE 'own' END, NOW(),
                CASE WHEN i IN (0, $2 - 1) THEN NULL ELSE NOW() END,
                CASE WHEN i IN (0, $2 - 1) THEN NULL ELSE 'owner' END,
                CASE WHEN i = 0 THEN 'none' ELSE 'key_device' END,
                CASE WHEN i = 0 THEN NULL ELSE encode(substr(sha256(($3 || 0)::bytea), 1, 16), 'hex')::uuid END,
                NOW() - INTERVAL '1 day' + i * INTERVAL '1 millisecond'
           FROM generate_series(0, $2 - 1) i",
    )
    .bind(user)
    .bind(N)
    .bind(&salt)
    .execute(&pool)
    .await
    .unwrap();
    let id = |i: i32| {
        let pool = pool.clone();
        let salt = salt.clone();
        async move {
            sqlx::query_scalar::<_, Uuid>(
                "SELECT encode(substr(sha256(($1 || $2)::bytea), 1, 16), 'hex')::uuid",
            )
            .bind(salt)
            .bind(i)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let (parent, last) = (id(0).await, id(N - 1).await);
    for analyzed in [false, true] {
        if analyzed {
            sqlx::query("ANALYZE approval_devices")
                .execute(&pool)
                .await
                .unwrap();
        }
        // The fastest of three calls counts; each result is checked.
        let mut conn = pool.acquire().await.unwrap();
        let mut times = Vec::new();
        for _ in 0..3 {
            let started = std::time::Instant::now();
            let named = vc_server::auth::added_by::named_by_removal(
                &mut conn,
                user,
                AuthenticatorRef::key_device(parent),
            )
            .await
            .unwrap();
            times.push(started.elapsed());
            let ids: Vec<Uuid> = named.added_through.iter().map(|n| n.id).collect();
            assert_eq!(ids, vec![last]);
            assert!(named.added_through[0].through.is_none());
        }
        let took = times.iter().min().copied().unwrap();
        assert!(
            took < Duration::from_millis(1500),
            "analyzed: {analyzed}, fastest of {times:?}"
        );
    }
}

#[derive(Clone, Copy, Debug)]
enum Path {
    OwnerDevice,
    KeyInvalidated,
    RepudiatedDevice,
    AdminDevice,
    Cli,
    Reenrolment,
    OwnerPasskey,
    AdminPasskey,
    RepudiatedPasskey,
}

/// Every way a key device or passkey is removed names what was added
/// through it; the children stay active and signed in.
#[sqlx::test]
async fn every_removal_path_names_the_children(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let (admin_sid, admin_token) = create_session_with_token(&pool, &app.config, admin).await;
    for path in [
        Path::OwnerDevice,
        Path::KeyInvalidated,
        Path::RepudiatedDevice,
        Path::AdminDevice,
        Path::Cli,
        Path::Reenrolment,
        Path::OwnerPasskey,
        Path::AdminPasskey,
        Path::RepudiatedPasskey,
    ] {
        let (user, name) = create_test_user(&pool).await;
        // The oldest phone acts for the owner (older than every event).
        let o = first_phone(&app, user).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        // The parent: a phone added through `o`, or a passkey (PC).
        let (removed, removed_table, child) = match path {
            Path::OwnerPasskey | Path::AdminPasskey | Path::RepudiatedPasskey => {
                let (pk, sid, token) = raw_passkey(&app, user, "Parent PC").await;
                origin_none(&pool, "passkeys", pk).await;
                let child = add_phone_from_pc(&app, user, sid, &token).await;
                (AuthenticatorRef::passkey(pk), "passkeys", child)
            }
            _ => {
                let p = add_phone(&app, &o, "Parent").await;
                let child = add_phone(&app, &p, "PC phone").await;
                // The parent's own session, for the paths that act from it.
                (
                    AuthenticatorRef::key_device(p.row_id),
                    "approval_devices",
                    {
                        if matches!(path, Path::KeyInvalidated) {
                            // Invalidated from the parent's own session.
                            let (s, b) = call(
                                &app,
                                Method::POST,
                                &format!("/api/approval-devices/{}/invalidated", p.row_id),
                                &p.access_token,
                                json!({}),
                            )
                            .await;
                            assert_eq!(s, 200, "{b}");
                        } else if matches!(path, Path::Reenrolment) {
                            grant_step_up(&pool, o.session_id.unwrap(), "enrollment.issue", "")
                                .await;
                            let (_, issued) = call(
                                &app,
                                Method::POST,
                                "/auth/enrollments",
                                &o.access_token,
                                json!({}),
                            )
                            .await;
                            let again = Phone {
                                key: p.signing_key.clone(),
                                device_id: p.device_id,
                            };
                            let (s, claimed) = claim_with(
                                &app,
                                issued["setup_token"].as_str().unwrap(),
                                &again,
                                "Parent",
                                good(),
                                "per_use",
                            )
                            .await;
                            assert_eq!(s, 201, "{claimed}");
                            let id = issued["enrollment_id"].as_str().unwrap();
                            let (s, r) =
                                type_code_on(&app, &o, id, claimed["code"].as_str().unwrap()).await;
                            assert_eq!(s, 200, "{r}");
                        }
                        child
                    },
                )
            }
        };
        let child_table = "approval_devices";
        match path {
            Path::KeyInvalidated | Path::Reenrolment => {}
            Path::OwnerDevice => remove_device(&app, &o, removed.id).await,
            Path::AdminDevice | Path::AdminPasskey => {
                grant_step_up(
                    &pool,
                    admin_sid,
                    "admin.authenticator.remove",
                    &removed.id.to_string(),
                )
                .await;
                let (s, b) = call(
                    &app,
                    Method::POST,
                    &format!(
                        "/api/admin/users/{user}/authenticators/{}/remove",
                        removed.id
                    ),
                    &admin_token,
                    json!({}),
                )
                .await;
                assert_eq!(s, 204, "{path:?} {b}");
            }
            Path::Cli => {
                let args: Vec<String> =
                    ["devices", "remove", name.as_str(), &removed.id.to_string()]
                        .iter()
                        .map(|s| (*s).to_string())
                        .collect();
                let cmd = vc_server::cli::Command::parse(&args).unwrap();
                let ctx = vc_server::cli::CliCtx {
                    db: app.pool.clone(),
                    redis: app.state.redis.clone(),
                    config: (*app.config).clone(),
                };
                vc_server::cli::run(&ctx, cmd, &mut CliOut::default())
                    .await
                    .unwrap();
            }
            Path::RepudiatedDevice | Path::RepudiatedPasskey => {
                let ev = added_event(&pool, user, removed).await;
                grant_step_up(
                    &pool,
                    o.session_id.unwrap(),
                    "event.repudiate",
                    &ev.to_string(),
                )
                .await;
                let (s, b) = call(
                    &app,
                    Method::POST,
                    &format!("/api/me/security-events/{ev}/repudiate"),
                    &o.access_token,
                    json!({}),
                )
                .await;
                assert_eq!(s, 200, "{path:?} {b}");
            }
            Path::OwnerPasskey => {
                grant_step_up(
                    &pool,
                    o.session_id.unwrap(),
                    "passkey.remove",
                    &removed.id.to_string(),
                )
                .await;
                let (s, b) = call(
                    &app,
                    Method::DELETE,
                    &format!("/auth/passkeys/{}", removed.id),
                    &o.access_token,
                    json!({}),
                )
                .await;
                assert_eq!(s, 200, "{path:?} {b}");
            }
        }
        assert_eq!(
            state(&pool, removed_table, removed.id).await,
            "revoked",
            "{path:?}"
        );
        let d = removal_details(&pool, removed.id).await;
        assert_eq!(
            d["added_through"],
            names(&[("key_device", child.row_id, "PC phone")]),
            "{path:?} {d}"
        );
        // Named only: the child is untouched.
        assert_eq!(
            state(&pool, child_table, child.row_id).await,
            "active",
            "{path:?}"
        );
        assert!(
            session_live(&pool, child.session_id.unwrap()).await,
            "{path:?}"
        );
    }
}

#[derive(Default)]
struct CliOut(Vec<String>);

impl vc_server::cli::CliIo for CliOut {
    fn print(&mut self, s: &str) {
        self.0.push(s.to_string());
    }

    async fn read_line(&mut self, _prompt: &str) -> std::io::Result<String> {
        Err(std::io::ErrorKind::UnexpectedEof.into())
    }
}

/// An authenticator whose origin is not known and that came after the
/// removed one may have been added through it: it is named apart, and the
/// notice never claims that nothing was added.
#[sqlx::test]
async fn unknown_origin_is_named_as_maybe(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    // Older and unknown: could not have come through `a`.
    let older = KeyDeviceFixture::insert(&pool, &app.config, user, "active").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let a = KeyDeviceFixture::insert(&pool, &app.config, user, "active").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    // Later and unknown (from before the origin was recorded).
    let later = KeyDeviceFixture::insert(&pool, &app.config, user, "active").await;
    let later_pk = raw_passkey(&app, user, "Old laptop").await.0;
    // Later and known to have no parent.
    let none = first_phone(&app, user).await;
    // Known child.
    let b = add_phone(&app, &a, "Pixel 9").await;
    remove_device(&app, &older, a.row_id).await;
    let d = removal_details(&pool, a.row_id).await;
    assert_eq!(
        d["added_through"],
        names(&[("key_device", b.row_id, "Pixel 9")]),
        "{d}"
    );
    assert_eq!(
        d["maybe_added_through"],
        names(&[
            ("key_device", later.row_id, "Pixel 8"),
            ("passkey", later_pk, "Old laptop"),
        ]),
        "{d}"
    );
    let _ = none;
    // Nothing revoked.
    assert_eq!(
        state(&pool, "approval_devices", later.row_id).await,
        "active"
    );
    assert_eq!(state(&pool, "passkeys", later_pk).await, "active");
}

/// The recovery contact set through the removed phone's step-up is named
/// while it is still the contact (exact: the same transaction).
#[sqlx::test]
async fn removal_names_the_contact_set_through_it(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Phone A").await;
    let (contact, contact_name) = create_test_user(&pool).await;
    name_contact(&app, &a, contact).await;
    remove_device(&app, &o, a.row_id).await;
    let d = removal_details(&pool, a.row_id).await;
    assert_eq!(
        d["recovery_contact_set_through"],
        json!({"user_id": contact, "username": contact_name, "by": by_device(a.row_id, "Phone A")}),
        "{d}"
    );
    // Nothing changed: the contact stays.
    let still: Option<Uuid> =
        sqlx::query_scalar("SELECT recovery_contact_id FROM users WHERE id = $1")
            .bind(user)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(still, Some(contact));

    // A contact set later through another authenticator is not named.
    let b = add_phone(&app, &o, "Phone B").await;
    let (other_contact, _) = create_test_user(&pool).await;
    name_contact(&app, &o, other_contact).await;
    remove_device(&app, &o, b.row_id).await;
    let d = removal_details(&pool, b.row_id).await;
    assert!(d.get("recovery_contact_set_through").is_none(), "{d}");
}

/// An `identity.link` step-up (what the authorize route records; the
/// provider's callback records nothing).
async fn link_step_up(pool: &PgPool, user: Uuid, by: &KeyDeviceFixture, provider: &str) {
    let mut conn = pool.acquire().await.unwrap();
    let mut ev = NewSecurityEvent::new(
        user,
        EventType::StepUpAction,
        Actor::User(user),
        json!({"action": "identity.link", "target_label": provider}),
    );
    ev.session_id = by.session_id;
    ev.authenticator = Some(AuthenticatorRef::key_device(by.row_id));
    record(&mut conn, ev).await.unwrap();
}

/// A linked identity, `created_at` = now + `offset` (an SQL interval).
async fn linked(pool: &PgPool, user: Uuid, provider: &str, offset: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO user_identities (user_id, provider_slug, subject, created_at)
         VALUES ($1, $2, $3, NOW() + $4::interval) RETURNING id",
    )
    .bind(user)
    .bind(provider)
    .bind(format!("{provider}-{}", Uuid::new_v4()))
    .bind(offset)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Which identity a link step-up linked is inferred from its provider and
/// the time, so the identity of that provider linked within the flow
/// lifetime after a step-up of the removed one is named as "may have been
/// linked through it"; every such step-up counts, never only the newest.
#[sqlx::test]
async fn identity_links_in_the_window_are_all_named_as_maybe(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Phone A").await;
    let y = add_phone(&app, &o, "Phone Y").await;
    // Linked a day before any step-up: never named.
    linked(&pool, user, "old", "-1 day").await;
    // Two step-ups for one provider (a first, then y), then that provider is
    // linked: both may have done it. Only y made a step-up for gitlab.
    link_step_up(&pool, user, &a, "github").await;
    link_step_up(&pool, user, &y, "github").await;
    link_step_up(&pool, user, &y, "gitlab").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let github = linked(&pool, user, "github", "0 seconds").await;
    // Another provider linked in the same window: only for the step-up made
    // for it.
    let gitlab = linked(&pool, user, "gitlab", "1 second").await;
    // A link just after the flow state's own lifetime (600 s), still in the
    // window: named for the step-up made for it.
    link_step_up(&pool, user, &a, "bitbucket").await;
    let late = linked(&pool, user, "bitbucket", "600.5 seconds").await;
    // A link after the window (twice the flow lifetime): not named.
    link_step_up(&pool, user, &a, "codeberg").await;
    linked(&pool, user, "codeberg", "21 minutes").await;
    // Linked in the window and unlinked since: not named.
    let gone = linked(&pool, user, "forgejo", "2 seconds").await;
    sqlx::query("DELETE FROM user_identities WHERE id = $1")
        .bind(gone)
        .execute(&pool)
        .await
        .unwrap();
    // `by`: the step-up of the removed phone itself. For github both made
    // one; each removal names its own.
    let for_a = json!([
        {"id": github, "provider": "github", "by": by_device(a.row_id, "Phone A")},
        {"id": late, "provider": "bitbucket", "by": by_device(a.row_id, "Phone A")},
    ]);
    let for_y = json!([
        {"id": github, "provider": "github", "by": by_device(y.row_id, "Phone Y")},
        {"id": gitlab, "provider": "gitlab", "by": by_device(y.row_id, "Phone Y")},
    ]);
    for (phone, expected) in [(&a, for_a), (&y, for_y)] {
        remove_device(&app, &o, phone.row_id).await;
        let d = removal_details(&pool, phone.row_id).await;
        assert_eq!(d["maybe_identities_linked_through"], expected, "{d}");
        assert!(d.get("identities_linked_through").is_none(), "{d}");
    }
    // A phone without a link step-up names none.
    let b = add_phone(&app, &o, "Phone B").await;
    remove_device(&app, &o, b.row_id).await;
    let d = removal_details(&pool, b.row_id).await;
    assert!(d.get("maybe_identities_linked_through").is_none(), "{d}");
    // Nothing changed: both identities stay linked.
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_identities WHERE id = ANY($1)")
        .bind(vec![github, gitlab])
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(n, 2);
}

/// Name `contact` from `dev`'s session (grant + PUT).
async fn name_contact(app: &TestApp, dev: &KeyDeviceFixture, contact: Uuid) {
    super::helpers::login::device_grant(
        app,
        dev,
        vc_server::auth::step_up::StepUpAction::RecoveryContactSet,
        &contact.to_string(),
    )
    .await;
    let (s, b) = call(
        app,
        Method::PUT,
        "/api/me/recovery-contact",
        &dev.access_token,
        json!({"user_id": contact}),
    )
    .await;
    assert_eq!(s, 200, "{b}");
}

/// The security log keeps every field of a removal event and adds the
/// named children in `details`.
#[sqlx::test]
async fn event_list_keeps_its_fields(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Phone A").await;
    let b = add_phone(&app, &a, "Phone B").await;
    remove_device(&app, &o, a.row_id).await;
    let (s, list) = call(
        &app,
        Method::GET,
        "/api/me/security-events",
        &b.access_token,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{list}");
    let ev = list["items"]
        .as_array()
        .expect("items")
        .iter()
        .find(|e| {
            e["event_type"] == "authenticator_removed"
                && e["authenticator"]["id"] == a.row_id.to_string()
        })
        .expect("the removal listed")
        .clone();
    for field in [
        "id",
        "event_type",
        "severity",
        "created_at",
        "subject_id",
        "actor",
        "authenticator",
        "details",
        "actions",
    ] {
        assert!(ev.get(field).is_some(), "{field} in {ev}");
    }
    assert_eq!(ev["severity"], "high");
    assert_eq!(ev["details"]["type"], "key_device");
    assert_eq!(ev["details"]["by"], "self");
    assert!(ev["details"]["ended_sessions"].is_number(), "{ev}");
    let entry = &ev["details"]["added_through"][0];
    assert!(entry["created_at"].is_string(), "{ev}");
    assert_eq!(
        json!([{"type": entry["type"], "id": entry["id"], "label": entry["label"]}]),
        names(&[("key_device", b.row_id, "Phone B")])
    );
}

/// A completed account request revokes the devices it named lost; the
/// removal of each names what was added through it, which stays.
#[sqlx::test]
async fn request_completion_names_what_the_lost_phone_added(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    // Two admins: one sets up, the other is an independent canceller.
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let adev = first_phone(&app, admin).await;
    let (other_admin, _) = create_test_user(&pool).await;
    make_admin(&pool, other_admin).await;
    first_phone(&app, other_admin).await;
    let (user, _) = create_test_user(&pool).await;
    sqlx::query("UPDATE users SET first_activity_at = NOW() - INTERVAL '1 day' WHERE id = $1")
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    let lost = first_phone(&app, user).await;
    let child = add_phone(&app, &lost, "Added by the lost phone").await;
    // The admin's recovery set-up names the lost phone.
    grant_step_up(
        &pool,
        adev.session_id.unwrap(),
        "admin.enrollment.issue",
        &user.to_string(),
    )
    .await;
    let (s, issued) = call(
        &app,
        Method::POST,
        &format!("/api/admin/users/{user}/enrollments"),
        &adev.access_token,
        json!({"mode": "recovery",
               "claimant_check": {"method": "called_back", "note": "called back"},
               "lost_device_ids": [lost.row_id]}),
    )
    .await;
    assert_eq!(s, 201, "{issued}");
    let phone = Phone::new();
    let (s, claimed) = claim_with(
        &app,
        issued["setup_token"].as_str().unwrap(),
        &phone,
        "New phone",
        good(),
        "per_use",
    )
    .await;
    assert_eq!(s, 201, "{claimed}");
    let id = issued["enrollment_id"].as_str().unwrap();
    let (s, b) = type_code_on(&app, &adev, id, claimed["code"].as_str().unwrap()).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(
        state(&pool, "approval_devices", lost.row_id).await,
        "active"
    );
    // The request's delay has passed; the minute sweep completes it.
    sqlx::query(
        "UPDATE account_requests SET ready_at = NOW() - INTERVAL '1 second' WHERE user_id = $1",
    )
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    vc_server::auth::timers::run_once(&app.state).await.unwrap();
    assert_eq!(
        state(&pool, "approval_devices", lost.row_id).await,
        "revoked"
    );
    let d = removal_details(&pool, lost.row_id).await;
    assert_eq!(d["by"], "request", "{d}");
    assert_eq!(
        d["added_through"],
        names(&[("key_device", child.row_id, "Added by the lost phone")]),
        "{d}"
    );
    // Named only: the child stays active and signed in.
    assert_eq!(
        state(&pool, "approval_devices", child.row_id).await,
        "active"
    );
    assert!(session_live(&pool, child.session_id.unwrap()).await);
}

// ============================================================================
// The removed phone's earlier keys, the tree's step-ups, factors
// ============================================================================

/// Set `target`'s install up again from `issuer` (an own set-up typed on
/// `issuer`) → the new key.
async fn reenrol_from(
    app: &TestApp,
    issuer: &KeyDeviceFixture,
    target: &KeyDeviceFixture,
    label: &str,
) -> KeyDeviceFixture {
    grant_step_up(
        &app.pool,
        issuer.session_id.unwrap(),
        "enrollment.issue",
        "",
    )
    .await;
    let (s, issued) = call(
        app,
        Method::POST,
        "/auth/enrollments",
        &issuer.access_token,
        json!({}),
    )
    .await;
    assert_eq!(s, 201, "{issued}");
    let again = Phone {
        key: target.signing_key.clone(),
        device_id: target.device_id,
    };
    let (s, claimed) = claim_with(
        app,
        issued["setup_token"].as_str().unwrap(),
        &again,
        label,
        good(),
        "per_use",
    )
    .await;
    assert_eq!(s, 201, "{claimed}");
    let id = issued["enrollment_id"].as_str().unwrap();
    let (s, b) = type_code_on(app, issuer, id, claimed["code"].as_str().unwrap()).await;
    assert_eq!(s, 200, "{b}");
    fixture_of(app, issuer.user_id, again).await
}

/// A phone set up again through a device it had added sits below that
/// device; its removal still names that device (the walk starts at every
/// key of the same install), one level and two levels down. Twin labels are
/// told apart by their creation time.
#[sqlx::test]
async fn reenrolled_phone_still_names_what_it_added(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    // One level: A adds B; from B, A's install is set up again as A'.
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Owner phone").await;
    let b = add_phone(&app, &a, "Owner phone").await;
    let a2 = reenrol_from(&app, &b, &a, "Owner phone").await;
    assert_eq!(
        parent(&pool, "approval_devices", a2.row_id).await,
        (Some("key_device".into()), Some(b.row_id))
    );
    remove_device(&app, &o, a2.row_id).await;
    let d = removal_details(&pool, a2.row_id).await;
    assert_eq!(
        d["added_through"],
        names(&[("key_device", b.row_id, "Owner phone")]),
        "{d}"
    );
    // Named only.
    assert_eq!(state(&pool, "approval_devices", b.row_id).await, "active");
    assert!(session_live(&pool, b.session_id.unwrap()).await);
    // The entry carries the creation time of B's row.
    let created: chrono::DateTime<chrono::Utc> =
        sqlx::query_scalar("SELECT created_at FROM approval_devices WHERE id = $1")
            .bind(b.row_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    let raw = raw_removal_details(&pool, a2.row_id).await;
    let at = chrono::DateTime::parse_from_rfc3339(
        raw["added_through"][0]["created_at"].as_str().unwrap(),
    )
    .unwrap();
    assert_eq!(at, created, "{raw}");

    // Two levels: A adds B, B adds C; from C, A's install is set up again.
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Owner phone").await;
    let b = add_phone(&app, &a, "B").await;
    let c = add_phone(&app, &b, "C").await;
    let a2 = reenrol_from(&app, &c, &a, "Owner phone").await;
    remove_device(&app, &o, a2.row_id).await;
    let d = removal_details(&pool, a2.row_id).await;
    assert_eq!(
        d["added_through"],
        names(&[("key_device", b.row_id, "B"), ("key_device", c.row_id, "C")]),
        "{d}"
    );
}

/// The recovery contact set and an identity linked with the step-up of a
/// phone added through A (removed since) are named on A's removal.
#[sqlx::test]
async fn contact_and_identity_set_through_the_tree_are_named(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Phone A").await;
    let b = add_phone(&app, &a, "Phone B").await;
    let (contact, contact_name) = create_test_user(&pool).await;
    name_contact(&app, &b, contact).await;
    link_step_up(&pool, user, &b, "github").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let github = linked(&pool, user, "github", "0 seconds").await;
    let c = add_phone(&app, &b, "Phone C").await;
    // B removes itself.
    remove_device(&app, &b, b.row_id).await;
    remove_device(&app, &o, a.row_id).await;
    let d = removal_details(&pool, a.row_id).await;
    assert_eq!(
        d["added_through"],
        names(&[("key_device", c.row_id, "Phone C")]),
        "{d}"
    );
    assert_eq!(
        d["recovery_contact_set_through"],
        json!({"user_id": contact, "username": contact_name,
               "by": by_device(b.row_id, "Phone B")}),
        "{d}"
    );
    assert_eq!(
        d["maybe_identities_linked_through"],
        json!([{"id": github, "provider": "github", "by": by_device(b.row_id, "Phone B")}]),
        "{d}"
    );
}

fn totp_for(secret: &str, name: &str) -> totp_rs::TOTP {
    totp_rs::TOTP::new(
        totp_rs::Algorithm::SHA1,
        6,
        1,
        30,
        totp_rs::Secret::Encoded(secret.to_string())
            .to_bytes()
            .unwrap(),
        Some("Kaiku".into()),
        name.into(),
    )
    .unwrap()
}

/// Password, authenticator app and recovery codes set through a phone of
/// the tree are named while they are still in force; a later change from
/// an authenticator outside the tree takes the name away.
#[sqlx::test]
async fn factors_set_through_it_are_named_while_in_force(pool: PgPool) {
    use fred::interfaces::KeysInterface;
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, name) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Phone A").await;
    let b = add_phone(&app, &a, "Phone B").await;
    let (asid, atoken) = (a.session_id.unwrap(), a.access_token.clone());
    // Password through A.
    grant_step_up(&pool, asid, "password.set", "").await;
    let (s, r) = call(
        &app,
        Method::POST,
        "/auth/me/password",
        &atoken,
        json!({"new_password": "Gruener-Hase-4711-Teich"}),
    )
    .await;
    assert_eq!(s, 200, "{r}");
    // Authenticator app through B (below A).
    grant_step_up(&pool, b.session_id.unwrap(), "totp.set", "").await;
    let (s, setup) = call(
        &app,
        Method::POST,
        "/auth/mfa/setup",
        &b.access_token,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{setup}");
    let totp = totp_for(setup["secret"].as_str().unwrap(), &name);
    let _: Result<(), _> = app
        .state
        .redis
        .del::<(), _>(format!("mfa:totp_step:{user}"))
        .await;
    let (s, r) = call(
        &app,
        Method::POST,
        "/auth/mfa/verify",
        &b.access_token,
        json!({"code": totp.generate_current().unwrap()}),
    )
    .await;
    assert_eq!(s, 200, "{r}");
    // Recovery codes through A.
    grant_step_up(&pool, asid, "recovery_codes.create", "").await;
    let (s, r) = call(
        &app,
        Method::POST,
        "/auth/recovery-codes",
        &atoken,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{r}");
    // The owner then renews the recovery codes from `o` (outside the tree):
    // the codes created through A are no longer in force.
    tokio::time::sleep(Duration::from_millis(5)).await;
    grant_step_up(&pool, o.session_id.unwrap(), "recovery_codes.create", "").await;
    let (s, r) = call(
        &app,
        Method::POST,
        "/auth/recovery-codes",
        &o.access_token,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{r}");

    remove_device(&app, &o, a.row_id).await;
    let d = removal_details(&pool, a.row_id).await;
    assert_eq!(
        d["password_set_through"]["by"],
        by_device(a.row_id, "Phone A"),
        "{d}"
    );
    assert!(d["password_set_through"]["set_at"].is_string(), "{d}");
    assert_eq!(
        d["totp_set_through"]["by"],
        by_device(b.row_id, "Phone B"),
        "{d}"
    );
    assert!(
        d.get("recovery_codes_set_through").is_none(),
        "renewed since: {d}"
    );
    // Nothing changed: the password and the TOTP secret stay.
    let (pw, secret): (bool, bool) = sqlx::query_as(
        "SELECT password_hash IS NOT NULL, mfa_secret IS NOT NULL FROM users WHERE id = $1",
    )
    .bind(user)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(pw && secret);
}

/// Recovery codes created through the removed phone and still in force are
/// named; a password changed since from outside the tree is not.
#[sqlx::test]
async fn recovery_codes_in_force_are_named_and_a_replaced_password_is_not(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Phone A").await;
    for (sid, token, pw) in [
        (
            a.session_id.unwrap(),
            a.access_token.clone(),
            "Gruener-Hase-4711-Teich",
        ),
        (
            o.session_id.unwrap(),
            o.access_token.clone(),
            "Blauer-Fuchs-0815-Wald",
        ),
    ] {
        grant_step_up(&pool, sid, "password.set", "").await;
        let (s, r) = call(
            &app,
            Method::POST,
            "/auth/me/password",
            &token,
            json!({"new_password": pw}),
        )
        .await;
        assert_eq!(s, 200, "{r}");
    }
    grant_step_up(&pool, a.session_id.unwrap(), "recovery_codes.create", "").await;
    let (s, r) = call(
        &app,
        Method::POST,
        "/auth/recovery-codes",
        &a.access_token,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{r}");
    remove_device(&app, &o, a.row_id).await;
    let d = removal_details(&pool, a.row_id).await;
    assert!(
        d.get("password_set_through").is_none(),
        "changed since by `o`: {d}"
    );
    assert!(d.get("totp_set_through").is_none(), "{d}");
    assert_eq!(
        d["recovery_codes_set_through"]["by"],
        by_device(a.row_id, "Phone A"),
        "{d}"
    );
}

/// Recovery codes created through `by` (full session + grant) → the codes.
async fn codes_through(app: &TestApp, by: &KeyDeviceFixture) -> Vec<String> {
    grant_step_up(
        &app.pool,
        by.session_id.unwrap(),
        "recovery_codes.create",
        "",
    )
    .await;
    let (s, r) = call(
        app,
        Method::POST,
        "/auth/recovery-codes",
        &by.access_token,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{r}");
    r["recovery_codes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c.as_str().unwrap().to_string())
        .collect()
}

/// The password set through `by` (full session + grant).
async fn password_through(app: &TestApp, by: &KeyDeviceFixture, pw: &str) {
    grant_step_up(&app.pool, by.session_id.unwrap(), "password.set", "").await;
    let (s, r) = call(
        app,
        Method::POST,
        "/auth/me/password",
        &by.access_token,
        json!({ "new_password": pw }),
    )
    .await;
    assert_eq!(s, 200, "{r}");
}

/// The authenticator app set through `by` (full session + grant).
async fn totp_through(app: &TestApp, by: &KeyDeviceFixture, name: &str) {
    use fred::interfaces::KeysInterface;
    grant_step_up(&app.pool, by.session_id.unwrap(), "totp.set", "").await;
    let (s, setup) = call(
        app,
        Method::POST,
        "/auth/mfa/setup",
        &by.access_token,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{setup}");
    let totp = totp_for(setup["secret"].as_str().unwrap(), name);
    let _: Result<(), _> = app
        .state
        .redis
        .del::<(), _>(format!("mfa:totp_step:{}", by.user_id))
        .await;
    let (s, r) = call(
        app,
        Method::POST,
        "/auth/mfa/verify",
        &by.access_token,
        json!({"code": totp.generate_current().unwrap()}),
    )
    .await;
    assert_eq!(s, 200, "{r}");
}

async fn usable_codes(pool: &PgPool, user: Uuid) -> i64 {
    vc_server::auth::recovery_codes::left(pool, user)
        .await
        .unwrap()
}

/// What a self-service request stages before Finish.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Staged {
    Phone,
    PhoneAndPassword,
    PhoneAndTotp,
}

/// A self-service recovery request started with one of `codes` and the
/// password `pw`, every key phone named lost; once ready a new phone (and
/// what `staged` adds) is staged and the request finished → Finish's body.
async fn self_request_finished(
    app: &TestApp,
    name: &str,
    codes: &[String],
    pw: &str,
    staged: Staged,
) -> Value {
    use super::account_requests::post;
    let (s, b) = post(
        app,
        "/auth/account-requests",
        None,
        &[("X-Kaiku-Client", "android")],
        json!({"username": name, "purpose": "recovery", "recovery_code": codes[0],
               "second": {"type": "password", "password": pw},
               "lost": "all_key_devices"}),
    )
    .await;
    assert_eq!(s, 201, "{b}");
    let secret = b["request_secret"].as_str().unwrap().to_string();
    let id: Uuid = b["request"]["id"].as_str().unwrap().parse().unwrap();
    sqlx::query("UPDATE account_requests SET ready_at = NOW() - INTERVAL '1 second' WHERE id = $1")
        .bind(id)
        .execute(&app.pool)
        .await
        .unwrap();
    vc_server::auth::timers::run_once(&app.state).await.unwrap();
    let hdr = [("X-Kaiku-Request-Secret", secret.as_str())];
    let (s, issued) = post(
        app,
        "/auth/account-requests/current/enrollments",
        None,
        &hdr,
        json!({}),
    )
    .await;
    assert_eq!(s, 201, "{issued}");
    let phone = Phone::new();
    let (s, own) = super::enrollments::claim_own(
        app,
        issued["setup_token"].as_str().unwrap(),
        &phone,
        ("X-Kaiku-Request-Secret", &secret),
    )
    .await;
    assert_eq!(s, 201, "{own}");
    let req = |method: Method, uri: &str, body: Value| {
        let req = super::helpers::login::peer_request(method, uri)
            .header("Content-Type", "application/json")
            .header("X-Kaiku-Request-Secret", secret.as_str())
            .body(axum::body::Body::from(body.to_string()))
            .unwrap();
        app.oneshot(req)
    };
    if staged == Staged::PhoneAndPassword {
        let resp = req(
            Method::PUT,
            "/auth/account-requests/current/password",
            json!({"password": "a perfectly fine passphrase 9"}),
        )
        .await;
        assert_eq!(resp.status().as_u16(), 200);
    }
    if staged == Staged::PhoneAndTotp {
        use fred::interfaces::KeysInterface;
        let resp = req(
            Method::POST,
            "/auth/account-requests/current/totp",
            json!({}),
        )
        .await;
        assert_eq!(resp.status().as_u16(), 200);
        let setup = super::helpers::body_to_json_lenient(resp).await;
        let totp = totp_for(setup["secret"].as_str().unwrap(), name);
        let user: Uuid = sqlx::query_scalar("SELECT id FROM users WHERE username = $1")
            .bind(name)
            .fetch_one(&app.pool)
            .await
            .unwrap();
        let _: Result<(), _> = app
            .state
            .redis
            .del::<(), _>(format!("mfa:totp_step:{user}"))
            .await;
        let resp = req(
            Method::POST,
            "/auth/account-requests/current/totp/verify",
            json!({"code": totp.generate_current().unwrap()}),
        )
        .await;
        assert_eq!(resp.status().as_u16(), 200);
    }
    let (s, done) = post(
        app,
        "/auth/account-requests/current/finish",
        None,
        &hdr,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{done}");
    assert_eq!(done["request"]["state"], "completed", "{done}");
    done
}

/// An account whose only key phone set the password and created the
/// recovery codes, plus an admin as canceller → (user, name, phone, codes).
async fn account_with_lost_phone(
    app: &TestApp,
    pw: &str,
) -> (Uuid, String, KeyDeviceFixture, Vec<String>) {
    super::account_requests::admin_with_device(app).await;
    let (user, name) = create_test_user(&app.pool).await;
    let lost = first_phone(app, user).await;
    password_through(app, &lost, pw).await;
    let codes = codes_through(app, &lost).await;
    (user, name, lost, codes)
}

/// A request an admin completes replaces nothing and voids the recovery
/// codes the lost phone had created: its removal does not name them as in
/// force.
#[sqlx::test]
async fn request_completion_by_an_admin_names_no_voided_codes(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let adev = first_phone(&app, admin).await;
    let (other_admin, _) = create_test_user(&pool).await;
    make_admin(&pool, other_admin).await;
    first_phone(&app, other_admin).await;
    let (user, _) = create_test_user(&pool).await;
    sqlx::query("UPDATE users SET first_activity_at = NOW() - INTERVAL '1 day' WHERE id = $1")
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    let lost = first_phone(&app, user).await;
    codes_through(&app, &lost).await;
    grant_step_up(
        &pool,
        adev.session_id.unwrap(),
        "admin.enrollment.issue",
        &user.to_string(),
    )
    .await;
    let (s, issued) = call(
        &app,
        Method::POST,
        &format!("/api/admin/users/{user}/enrollments"),
        &adev.access_token,
        json!({"mode": "recovery",
               "claimant_check": {"method": "called_back", "note": "called back"},
               "lost_device_ids": [lost.row_id]}),
    )
    .await;
    assert_eq!(s, 201, "{issued}");
    let phone = Phone::new();
    let (s, claimed) = claim_with(
        &app,
        issued["setup_token"].as_str().unwrap(),
        &phone,
        "New phone",
        good(),
        "per_use",
    )
    .await;
    assert_eq!(s, 201, "{claimed}");
    let id = issued["enrollment_id"].as_str().unwrap();
    let (s, b) = type_code_on(&app, &adev, id, claimed["code"].as_str().unwrap()).await;
    assert_eq!(s, 200, "{b}");
    sqlx::query(
        "UPDATE account_requests SET ready_at = NOW() - INTERVAL '1 second' WHERE user_id = $1",
    )
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    vc_server::auth::timers::run_once(&app.state).await.unwrap();
    assert_eq!(
        state(&pool, "approval_devices", lost.row_id).await,
        "revoked"
    );
    let d = removal_details(&pool, lost.row_id).await;
    assert_eq!(d["by"], "request", "{d}");
    assert!(
        d.get("recovery_codes_set_through").is_none(),
        "the request voided them: {d}"
    );
    assert_eq!(usable_codes(&pool, user).await, 0);
}

/// A self-service request finished with a new phone shows a new set of
/// recovery codes: the removal of the lost phone that created the old set
/// does not name it. The password it set, unchanged, is still named.
#[sqlx::test]
async fn request_completion_by_the_owner_names_no_replaced_codes(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let pw = "Gruener-Hase-4711-Teich";
    let (user, name, lost, codes) = account_with_lost_phone(&app, pw).await;
    let done = self_request_finished(&app, &name, &codes, pw, Staged::Phone).await;
    let shown = done["recovery_codes"].as_array().unwrap();
    assert_eq!(shown.len(), 10, "{done}");
    assert!(shown
        .iter()
        .all(|c| !codes.contains(&c.as_str().unwrap().to_string())));
    assert_eq!(usable_codes(&pool, user).await, 10);
    assert_eq!(
        state(&pool, "approval_devices", lost.row_id).await,
        "revoked"
    );
    let d = removal_details(&pool, lost.row_id).await;
    assert_eq!(d["by"], "request", "{d}");
    assert!(
        d.get("recovery_codes_set_through").is_none(),
        "the request replaced them: {d}"
    );
    assert_eq!(
        d["password_set_through"]["by"],
        by_device(lost.row_id, "Pixel 8"),
        "{d}"
    );
}

/// A password the completing request replaced is not named; the
/// authenticator app the lost phone set, unchanged, still is.
#[sqlx::test]
async fn request_completion_names_no_password_it_replaced(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let pw = "Gruener-Hase-4711-Teich";
    let (_, name, lost, codes) = account_with_lost_phone(&app, pw).await;
    totp_through(&app, &lost, &name).await;
    self_request_finished(&app, &name, &codes, pw, Staged::PhoneAndPassword).await;
    let d = removal_details(&pool, lost.row_id).await;
    assert_eq!(d["by"], "request", "{d}");
    assert!(d.get("password_set_through").is_none(), "{d}");
    assert_eq!(
        d["totp_set_through"]["by"],
        by_device(lost.row_id, "Pixel 8"),
        "{d}"
    );
}

/// An authenticator app the completing request replaced is not named; the
/// password the lost phone set, unchanged, still is.
#[sqlx::test]
async fn request_completion_names_no_authenticator_app_it_replaced(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let pw = "Gruener-Hase-4711-Teich";
    let (_, name, lost, codes) = account_with_lost_phone(&app, pw).await;
    totp_through(&app, &lost, &name).await;
    self_request_finished(&app, &name, &codes, pw, Staged::PhoneAndTotp).await;
    let d = removal_details(&pool, lost.row_id).await;
    assert_eq!(d["by"], "request", "{d}");
    assert!(d.get("totp_set_through").is_none(), "{d}");
    assert_eq!(
        d["password_set_through"]["by"],
        by_device(lost.row_id, "Pixel 8"),
        "{d}"
    );
}

/// A recovery-code set whose every code is used is no longer named; one
/// with nine codes left still is.
#[sqlx::test]
async fn used_up_recovery_codes_are_not_named(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    for (used, named) in [(1_i64, true), (10, false)] {
        let (user, _) = create_test_user(&pool).await;
        let o = first_phone(&app, user).await;
        let a = add_phone(&app, &o, "Phone A").await;
        codes_through(&app, &a).await;
        // What signing a request with a code does to it (`used_at`).
        sqlx::query(
            "UPDATE recovery_codes SET used_at = NOW()
              WHERE id IN (SELECT id FROM recovery_codes WHERE user_id = $1
                            ORDER BY created_at, id LIMIT $2)",
        )
        .bind(user)
        .bind(used)
        .execute(&pool)
        .await
        .unwrap();
        assert_eq!(usable_codes(&pool, user).await, 10 - used);
        remove_device(&app, &o, a.row_id).await;
        let d = removal_details(&pool, a.row_id).await;
        if named {
            assert_eq!(
                d["recovery_codes_set_through"]["by"],
                by_device(a.row_id, "Phone A"),
                "{used} used: {d}"
            );
        } else {
            assert!(
                d.get("recovery_codes_set_through").is_none(),
                "{used} used: {d}"
            );
        }
    }
}

/// A password marked compromised and made active again with
/// `kaiku-admin factor reset` is the same secret, but no longer named by the
/// removal of the phone it was set through (its generation changed when it
/// was marked compromised).
#[sqlx::test]
async fn a_password_reset_after_compromise_is_no_longer_named(pool: PgPool) {
    use vc_server::auth::factors::{self, Factor, FactorRef, StateCause};
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, name) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Phone A").await;
    let pw = "Gruener-Hase-4711-Teich";
    password_through(&app, &a, pw).await;
    let hash_before: String = sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1")
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap();
    let ctx = vc_server::auth::ctx::AuthCtx::from(&app.state);
    let mut tx = pool.begin().await.unwrap();
    let generation = factors::states(&mut tx, user)
        .await
        .unwrap()
        .password
        .generation;
    assert!(factors::mark_compromised_tx(
        &mut tx,
        &ctx,
        user,
        FactorRef {
            factor: Factor::Password,
            generation,
        },
        StateCause::Report,
        Actor::System,
    )
    .await
    .unwrap());
    tx.commit().await.unwrap();
    let cli = vc_server::cli::CliCtx {
        db: app.pool.clone(),
        redis: app.state.redis.clone(),
        config: (*app.config).clone(),
    };
    let args: Vec<String> = vec![
        "factor".into(),
        "reset".into(),
        name.clone(),
        "password".into(),
    ];
    let mut out = CliOut::default();
    vc_server::cli::run(
        &cli,
        vc_server::cli::Command::parse(&args).unwrap(),
        &mut out,
    )
    .await
    .unwrap();
    let (hash, pw_state): (String, String) =
        sqlx::query_as("SELECT password_hash, password_state FROM users WHERE id = $1")
            .bind(user)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((hash == hash_before, pw_state.as_str()), (true, "active"));
    remove_device(&app, &o, a.row_id).await;
    let d = removal_details(&pool, a.row_id).await;
    assert!(d.get("password_set_through").is_none(), "{d}");
}

/// `kaiku-admin devices list` shows what each device and passkey was added
/// through; `devices remove` prints what the removal names.
#[sqlx::test]
async fn command_line_shows_origin_and_what_a_removal_names(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, name) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Phone A").await;
    let b = add_phone(&app, &a, "Phone B").await;
    let pk = add_passkey(&app, a.session_id.unwrap(), &a.access_token, "Laptop").await;
    let unknown = KeyDeviceFixture::insert(&pool, &app.config, user, "active").await;
    let ctx = vc_server::cli::CliCtx {
        db: app.pool.clone(),
        redis: app.state.redis.clone(),
        config: (*app.config).clone(),
    };
    let run = |args: Vec<String>| {
        let ctx = &ctx;
        async move {
            let cmd = vc_server::cli::Command::parse(&args).unwrap();
            let mut out = CliOut::default();
            vc_server::cli::run(ctx, cmd, &mut out).await.unwrap();
            out.0
        }
    };
    let listed = run(vec!["devices".into(), "list".into(), name.clone()]).await;
    let text = listed.join("\n");
    let line_after = |id: Uuid| -> String {
        let i = listed
            .iter()
            .position(|l| l.starts_with(&id.to_string()))
            .unwrap_or_else(|| panic!("{id} listed: {text}"));
        listed[i + 1].clone()
    };
    assert!(
        line_after(o.row_id).contains("added through: nothing"),
        "{text}"
    );
    assert!(
        line_after(b.row_id).contains(&format!("key phone 'Phone A' {}", a.row_id)),
        "{text}"
    );
    assert!(
        line_after(pk).contains(&format!("key phone 'Phone A' {}", a.row_id)),
        "{text}"
    );
    assert!(line_after(unknown.row_id).contains("unknown"), "{text}");
    assert!(text.contains("Passkeys"), "{text}");

    let removed = run(vec![
        "devices".into(),
        "remove".into(),
        name.clone(),
        a.row_id.to_string(),
    ])
    .await;
    let text = removed.join("\n");
    assert!(text.contains("Removed 'Phone A'"), "{text}");
    assert!(text.contains("Added through it and still active"), "{text}");
    assert!(
        text.contains(&format!("key phone 'Phone B'  {}", b.row_id)),
        "{text}"
    );
    assert!(text.contains(&format!("passkey 'Laptop'  {pk}")), "{text}");
    assert!(text.contains("May have been added through it"), "{text}");
    assert!(text.contains(&unknown.row_id.to_string()), "{text}");
    assert!(
        text.contains("It was itself added through key phone 'Pixel 8'"),
        "{text}"
    );
    assert!(
        text.contains("Passkeys are removed in the admin panel"),
        "{text}"
    );
    assert!(!text.contains("Nothing"), "{text}");
    // Named only.
    assert_eq!(state(&pool, "approval_devices", b.row_id).await, "active");
    assert_eq!(state(&pool, "passkeys", pk).await, "active");
    // B came from A (removed now).
    let removed = run(vec![
        "devices".into(),
        "remove".into(),
        name.clone(),
        b.row_id.to_string(),
    ])
    .await;
    let text = removed.join("\n");
    assert!(
        text.contains("It was itself added through key phone 'Phone A'")
            && text.contains("(removed)"),
        "{text}"
    );
    // A removal with nothing recorded says what the tool cannot know.
    let removed = run(vec![
        "devices".into(),
        "remove".into(),
        name.clone(),
        unknown.row_id.to_string(),
    ])
    .await;
    let text = removed.join("\n");
    assert!(
        text.contains("Nothing is recorded as added or set through it"),
        "{text}"
    );
    assert!(text.contains("have no such record"), "{text}");
    assert!(text.contains("renew the password"), "{text}");
}

// ============================================================================
// Several devices of one action, copies, the step-up's producer, accounts
// ============================================================================

/// A completed request with two lost phones (L2 added through L1, C through
/// L2): every lost phone is revoked before any notice is written, so L1's
/// notice does not list L2 as still active; C is named once in each.
#[sqlx::test]
async fn request_with_several_lost_phones_names_none_of_them(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let adev = first_phone(&app, admin).await;
    let (other_admin, _) = create_test_user(&pool).await;
    make_admin(&pool, other_admin).await;
    first_phone(&app, other_admin).await;
    let (user, _) = create_test_user(&pool).await;
    sqlx::query("UPDATE users SET first_activity_at = NOW() - INTERVAL '1 day' WHERE id = $1")
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    let l1 = first_phone(&app, user).await;
    let l2 = add_phone(&app, &l1, "Lost 2").await;
    let c = add_phone(&app, &l2, "Child").await;
    grant_step_up(
        &pool,
        adev.session_id.unwrap(),
        "admin.enrollment.issue",
        &user.to_string(),
    )
    .await;
    let (s, issued) = call(
        &app,
        Method::POST,
        &format!("/api/admin/users/{user}/enrollments"),
        &adev.access_token,
        json!({"mode": "recovery",
               "claimant_check": {"method": "called_back", "note": "called back"},
               "lost_device_ids": [l1.row_id, l2.row_id]}),
    )
    .await;
    assert_eq!(s, 201, "{issued}");
    let phone = Phone::new();
    let (s, claimed) = claim_with(
        &app,
        issued["setup_token"].as_str().unwrap(),
        &phone,
        "New phone",
        good(),
        "per_use",
    )
    .await;
    assert_eq!(s, 201, "{claimed}");
    let id = issued["enrollment_id"].as_str().unwrap();
    let (s, b) = type_code_on(&app, &adev, id, claimed["code"].as_str().unwrap()).await;
    assert_eq!(s, 200, "{b}");
    sqlx::query(
        "UPDATE account_requests SET ready_at = NOW() - INTERVAL '1 second' WHERE user_id = $1",
    )
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    vc_server::auth::timers::run_once(&app.state).await.unwrap();
    let child = names(&[("key_device", c.row_id, "Child")]);
    for lost in [&l1, &l2] {
        assert_eq!(
            state(&pool, "approval_devices", lost.row_id).await,
            "revoked"
        );
        let d = removal_details(&pool, lost.row_id).await;
        assert_eq!(d["added_through"], child, "{d}");
    }
    // Another lost phone is never listed as still active, but it can be
    // named as the way a remaining one came in (L1's notice: C through L2)
    // and as what the removed one was itself added through (L2's: L1).
    let d1 = removal_details_full(&pool, l1.row_id).await;
    assert_eq!(
        d1["added_through"][0]["through"],
        through("key_device", l2.row_id, "Lost 2"),
        "{d1}"
    );
    let d2 = removal_details_full(&pool, l2.row_id).await;
    assert!(d2["added_through"][0].get("through").is_none(), "{d2}");
    let parent = &d2["removed_was_added_through"];
    assert_eq!(
        (
            &parent["type"],
            &parent["id"],
            &parent["label"],
            &parent["active"]
        ),
        (
            &json!("key_device"),
            &json!(l1.row_id),
            &json!("Pixel 8"),
            &json!(false)
        ),
        "{d2}"
    );
    assert_eq!(state(&pool, "approval_devices", c.row_id).await, "active");
}

/// The removal's copies: the recovery contact's carries none of the named
/// details; an administrator's keeps what an administrator could see
/// before (authenticators, contact, factors) but not the linked identities,
/// also in the admin log; the owner's keeps everything.
#[sqlx::test]
async fn copies_show_nothing_new_to_their_readers(pool: PgPool) {
    use vc_server::security_events::notices::{deliver, notices_by_message};
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Phone A").await;
    let b = add_phone(&app, &a, "Phone B").await;
    // A confirmed recovery contact, named through A.
    let (contact, _) = create_test_user(&pool).await;
    let cdev = first_phone(&app, contact).await;
    name_contact(&app, &a, contact).await;
    let (s, r) = call(
        &app,
        Method::POST,
        &format!("/api/me/recovery-contact-for/{user}/confirm"),
        &cdev.access_token,
        json!({}),
    )
    .await;
    assert!(s == 200 || s == 204, "{s} {r}");
    link_step_up(&pool, user, &a, "github").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    linked(&pool, user, "github", "0 seconds").await;
    remove_device(&app, &o, a.row_id).await;
    let event: Uuid = sqlx::query_scalar(
        "SELECT id FROM security_events WHERE authenticator_id = $1
            AND event_type = 'authenticator_removed'",
    )
    .bind(a.row_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    deliver(&app.state, &[event]).await.unwrap();
    let copy_of = |reader: Uuid| {
        let pool = pool.clone();
        async move {
            // The route's own delivery may still be running: wait for it.
            for _ in 0..50 {
                let mut conn = pool.acquire().await.unwrap();
                let notices = notices_by_message(&mut conn, reader, None, None)
                    .await
                    .unwrap();
                if let Some(ev) = notices
                    .values()
                    .flat_map(|n| n.events.iter())
                    .find(|e| e.id == event)
                {
                    return ev.details.clone();
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            panic!("a copy for {reader}")
        }
    };
    let own = copy_of(user).await;
    assert_eq!(own["added_through"][0]["id"], json!(b.row_id), "{own}");
    assert!(own.get("recovery_contact_set_through").is_some(), "{own}");
    assert!(
        own.get("maybe_identities_linked_through").is_some(),
        "{own}"
    );
    assert!(own.get("removed_was_added_through").is_some(), "{own}");
    let for_contact = copy_of(contact).await;
    for key in [
        "added_through",
        "maybe_added_through",
        "removed_was_added_through",
        "recovery_contact_set_through",
        "maybe_identities_linked_through",
    ] {
        assert!(for_contact.get(key).is_none(), "{key} in {for_contact}");
    }
    assert_eq!(for_contact["by"], "self", "the existing fields stay");
    // An administrator reads the notice copy without elevation: none of the
    // named details (without elevation an admin sees a member's devices and
    // contact, not where they came from or what set what).
    let for_admin = copy_of(admin).await;
    for key in [
        "added_through",
        "maybe_added_through",
        "removed_was_added_through",
        "recovery_contact_set_through",
        "maybe_identities_linked_through",
    ] {
        assert!(for_admin.get(key).is_none(), "{key} in {for_admin}");
    }
    assert_eq!(for_admin["by"], "self", "the existing fields stay");
    // The admin log of that member.
    let token = super::helpers::create_elevated_session(&pool, &app.config, admin).await;
    let (s, list) = call(
        &app,
        Method::GET,
        &format!("/api/admin/security-events?user_id={user}"),
        &token,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{list}");
    let ev = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == json!(event))
        .expect("listed")
        .clone();
    assert_eq!(
        ev["details"]["added_through"][0]["id"],
        json!(b.row_id),
        "{ev}"
    );
    assert!(
        ev["details"]
            .get("maybe_identities_linked_through")
            .is_none(),
        "{ev}"
    );
}

/// A step-up grant on `sid` produced by `by` (another authenticator than the
/// session's own), as a step-up with a second passkey stores it.
async fn grant_by(pool: &PgPool, sid: Uuid, user: Uuid, action: &str, by: AuthenticatorRef) {
    sqlx::query(
        "INSERT INTO step_up_grants (id, session_id, user_id, action, target_hash, target, via,
                                     authenticator_type, authenticator_id, created_at, expires_at)
         VALUES ($1, $2, $3, $4, $5, '', 'passkey', $6, $7, NOW(), NOW() + INTERVAL '300 seconds')",
    )
    .bind(Uuid::new_v4())
    .bind(sid)
    .bind(user)
    .bind(action)
    .bind(vc_server::approvals::context::target_hash("").to_vec())
    .bind(by.as_str())
    .bind(by.id)
    .execute(pool)
    .await
    .unwrap();
}

/// The origin is the authenticator that made the step-up, not the one the
/// session signed in with.
#[sqlx::test]
async fn origin_is_the_step_up_producer_not_the_session(pool: PgPool) {
    use super::passkeys_step_up::post;
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    first_phone(&app, user).await;
    let (p1, sid, token) = raw_passkey(&app, user, "Signed in with").await;
    let (p2, _, _) = raw_passkey(&app, user, "Confirmed with").await;
    // "Add a phone" from the PC session, confirmed with the other passkey.
    grant_by(
        &pool,
        sid,
        user,
        "enrollment.issue",
        AuthenticatorRef::passkey(p2),
    )
    .await;
    let (s, issued) = call(&app, Method::POST, "/auth/enrollments", &token, json!({})).await;
    assert_eq!(s, 201, "{issued}");
    let phone = Phone::new();
    let (s, claimed) = claim_with(
        &app,
        issued["setup_token"].as_str().unwrap(),
        &phone,
        "PC phone",
        good(),
        "per_use",
    )
    .await;
    assert_eq!(s, 201, "{claimed}");
    let id = issued["enrollment_id"].as_str().unwrap();
    let (s, b) = call(
        &app,
        Method::POST,
        &format!("/auth/enrollments/{id}/confirm"),
        &token,
        json!({"code": claimed["code"]}),
    )
    .await;
    assert_eq!(s, 200, "{b}");
    let dev = fixture_of(&app, user, phone).await;
    assert_eq!(
        parent(&pool, "approval_devices", dev.row_id).await,
        (Some("passkey".into()), Some(p2))
    );
    // A passkey added in that session with the other passkey's step-up.
    grant_by(
        &pool,
        sid,
        user,
        "passkey.add",
        AuthenticatorRef::passkey(p2),
    )
    .await;
    let (s, start) = post(
        &app,
        "/auth/passkeys/register/start",
        Some(&token),
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{start}");
    let cred = SoftAuthenticator::new().register(TEST_ORIGIN, &start["options"]);
    let (s, r) = post(
        &app,
        "/auth/passkeys/register/finish",
        Some(&token),
        json!({"ceremony_id": start["ceremony_id"], "credential": cred}),
    )
    .await;
    assert_eq!(s, 201, "{r}");
    let added: Uuid = r["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(
        parent(&pool, "passkeys", added).await,
        (Some("passkey".into()), Some(p2))
    );
    let _ = p1;
}

/// An origin pointing into another account (wrong data) never names that
/// account's devices, and another account's rows never enter the walk.
#[sqlx::test]
async fn another_accounts_devices_are_never_named(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (u1, _) = create_test_user(&pool).await;
    let (u2, _) = create_test_user(&pool).await;
    let x = first_phone(&app, u1).await;
    let z = first_phone(&app, u2).await;
    let y = add_phone(&app, &z, "Y").await;
    // u1's X recorded as added through u2's Y.
    sqlx::query(
        "UPDATE approval_devices SET added_by_type = 'key_device', added_by_id = $2 WHERE id = $1",
    )
    .bind(x.row_id)
    .bind(y.row_id)
    .execute(&pool)
    .await
    .unwrap();
    remove_device(&app, &z, y.row_id).await;
    let d = removal_details(&pool, y.row_id).await;
    assert!(d.get("added_through").is_none(), "{d}");
    assert!(d.get("maybe_added_through").is_none(), "{d}");
    assert_eq!(state(&pool, "approval_devices", x.row_id).await, "active");
}

// ============================================================================
// Earlier keys are what the server replaced; where the removed one came from
// ============================================================================

/// A device claimed with the install id of an old, removed phone inherits
/// nothing from it: removing it names only what was really added through it
/// (an install id alone, its key already removed, links nothing).
#[sqlx::test]
async fn a_reused_install_id_inherits_nothing(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let r = first_phone(&app, user).await;
    let o = add_phone(&app, &r, "Owner phone").await;
    let laptop = add_passkey(&app, o.session_id.unwrap(), &o.access_token, "Owner laptop").await;
    let tablet = add_phone(&app, &o, "Owner tablet").await;
    // R retired by the owner from O.
    remove_device(&app, &o, r.row_id).await;
    // From O, a device is set up with R's install id (nothing is replaced).
    grant_step_up(&pool, o.session_id.unwrap(), "enrollment.issue", "").await;
    let (_, issued) = call(
        &app,
        Method::POST,
        "/auth/enrollments",
        &o.access_token,
        json!({}),
    )
    .await;
    let reused = Phone {
        key: p256::ecdsa::SigningKey::random(&mut rand::rngs::OsRng),
        device_id: r.device_id,
    };
    let b = claim_and_answer_phone(&app, &o, &issued, reused, "Owner phone").await;
    assert_eq!(
        sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT replaces_id FROM approval_devices WHERE id = $1"
        )
        .bind(b.row_id)
        .fetch_one(&pool)
        .await
        .unwrap(),
        None
    );
    remove_device(&app, &o, b.row_id).await;
    let d = removal_details(&pool, b.row_id).await;
    assert!(d.get("added_through").is_none(), "{d}");
    // The owner's devices stay and are not named.
    assert_eq!(state(&pool, "passkeys", laptop).await, "active");
    assert_eq!(
        state(&pool, "approval_devices", tablet.row_id).await,
        "active"
    );
}

async fn claim_and_answer_phone(
    app: &TestApp,
    issuer: &KeyDeviceFixture,
    issued: &Value,
    phone: Phone,
    label: &str,
) -> KeyDeviceFixture {
    let (s, claimed) = claim_with(
        app,
        issued["setup_token"].as_str().unwrap(),
        &phone,
        label,
        good(),
        "per_use",
    )
    .await;
    assert_eq!(s, 201, "{claimed}");
    let id = issued["enrollment_id"].as_str().unwrap();
    let (s, b) = type_code_on(app, issuer, id, claimed["code"].as_str().unwrap()).await;
    assert_eq!(s, 200, "{b}");
    fixture_of(app, issuer.user_id, phone).await
}

/// The removal names what the removed one itself was added through: after
/// its old key was reported invalid (nothing replaced), the phone set up
/// again from B names B; an honest new phone names the old one; unknown or
/// no origin → absent.
#[sqlx::test]
async fn removal_names_where_the_removed_one_came_from(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Owner phone").await;
    let b = add_phone(&app, &a, "Thief phone").await;
    // A's key reported invalid: revoked, nothing replaced later.
    let (s, r) = call(
        &app,
        Method::POST,
        &format!("/api/approval-devices/{}/invalidated", a.row_id),
        &a.access_token,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{r}");
    let a2 = reenrol_from(&app, &b, &a, "Owner phone").await;
    assert_eq!(
        sqlx::query_scalar::<_, Option<Uuid>>(
            "SELECT replaces_id FROM approval_devices WHERE id = $1"
        )
        .bind(a2.row_id)
        .fetch_one(&pool)
        .await
        .unwrap(),
        None,
        "the old key was already revoked: nothing replaced"
    );
    remove_device(&app, &o, a2.row_id).await;
    let d = removal_details(&pool, a2.row_id).await;
    let p = &d["removed_was_added_through"];
    assert_eq!(
        (
            p["type"].as_str(),
            p["id"].as_str(),
            p["label"].as_str(),
            p["active"].as_bool()
        ),
        (
            Some("key_device"),
            Some(b.row_id.to_string().as_str()),
            Some("Thief phone"),
            Some(true)
        ),
        "{d}"
    );
    assert!(p["created_at"].is_string(), "{d}");
    // Named only.
    assert_eq!(state(&pool, "approval_devices", b.row_id).await, "active");

    // Honest: a new phone set up with the old one names the old one.
    let n = add_phone(&app, &o, "New phone").await;
    remove_device(&app, &n, o.row_id).await;
    let d = removal_details(&pool, o.row_id).await;
    assert!(
        d.get("removed_was_added_through").is_none(),
        "o has no parent: {d}"
    );
    remove_device(&app, &b, n.row_id).await;
    let d = removal_details(&pool, n.row_id).await;
    assert_eq!(d["removed_was_added_through"]["id"], json!(o.row_id), "{d}");
    assert_eq!(
        d["removed_was_added_through"]["active"],
        json!(false),
        "{d}"
    );

    // Unknown origin: absent.
    let unknown = KeyDeviceFixture::insert(&pool, &app.config, user, "active").await;
    remove_device(&app, &b, unknown.row_id).await;
    let d = removal_details(&pool, unknown.row_id).await;
    assert!(d.get("removed_was_added_through").is_none(), "{d}");
}

// ============================================================================
// Replaced keys, the parent of each entry, the command-line lines
// ============================================================================

/// One copy of `event` as `reader` reads it in its notices (waits for the
/// route's own delivery).
async fn notice_copy(pool: &PgPool, reader: Uuid, event: Uuid) -> Value {
    use vc_server::security_events::notices::notices_by_message;
    for _ in 0..50 {
        let mut conn = pool.acquire().await.unwrap();
        let notices = notices_by_message(&mut conn, reader, None, None)
            .await
            .unwrap();
        if let Some(ev) = notices
            .values()
            .flat_map(|n| n.events.iter())
            .find(|e| e.id == event)
        {
            return ev.details.clone();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("a copy for {reader}")
}

/// `{type, id, label}` of a key device as `by` names it.
fn by_device(id: Uuid, label: &str) -> Value {
    json!({"type": "key_device", "id": id, "label": label})
}

/// `{type, id, label}` of a `through`.
fn through(kind: &str, id: Uuid, label: &str) -> Value {
    json!({"type": kind, "id": id, "label": label})
}

/// A key set up under the install id of another live key of the account
/// replaces it: the removal of the new key names the earlier key in
/// `replaced_keys`, an entry that came in through the earlier key carries
/// `through` = that key, a grandchild the child in between, and an entry
/// added through the removed key itself none. An honest re-set-up of the
/// same phone has the same shape.
#[sqlx::test]
async fn replaced_keys_and_the_parent_of_each_entry_are_named(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    for same_phone in [false, true] {
        let (user, _) = create_test_user(&pool).await;
        let o = first_phone(&app, user).await;
        let k1 = add_phone(&app, &o, "Phone 1").await;
        let c1 = add_phone(&app, &k1, "Child 1").await;
        let g = add_phone(&app, &c1, "Grandchild").await;
        let k2 = if same_phone {
            reenrol_from(&app, &o, &k1, "Phone 2").await
        } else {
            grant_step_up(&pool, o.session_id.unwrap(), "enrollment.issue", "").await;
            let (_, issued) = call(
                &app,
                Method::POST,
                "/auth/enrollments",
                &o.access_token,
                json!({}),
            )
            .await;
            let other_key = Phone {
                key: p256::ecdsa::SigningKey::random(&mut rand::rngs::OsRng),
                device_id: k1.device_id,
            };
            claim_and_answer_phone(&app, &o, &issued, other_key, "Phone 2").await
        };
        assert_eq!(state(&pool, "approval_devices", k1.row_id).await, "revoked");
        let c2 = add_phone(&app, &k2, "Child 2").await;
        remove_device(&app, &o, k2.row_id).await;
        let d = removal_details_full(&pool, k2.row_id).await;
        let keys = d["replaced_keys"].as_array().expect("replaced_keys");
        assert_eq!(keys.len(), 1, "{d}");
        assert_eq!(keys[0]["id"], json!(k1.row_id), "{d}");
        assert_eq!(keys[0]["label"], "Phone 1", "{d}");
        assert!(
            keys[0]["created_at"].is_string() && keys[0]["revoked_at"].is_string(),
            "{d}"
        );
        assert_eq!(
            d["added_through"],
            json!([
                {"type": "key_device", "id": c1.row_id, "label": "Child 1",
                 "through": through("key_device", k1.row_id, "Phone 1")},
                {"type": "key_device", "id": g.row_id, "label": "Grandchild",
                 "through": through("key_device", c1.row_id, "Child 1")},
                {"type": "key_device", "id": c2.row_id, "label": "Child 2"},
            ]),
            "same phone: {same_phone}: {d}"
        );
        // Named only.
        for x in [&c1, &g, &c2] {
            assert_eq!(state(&pool, "approval_devices", x.row_id).await, "active");
        }
    }
}

/// Both new fields follow the copy rule: the owner's copy and the elevated
/// admin log carry them; the recovery contact's and an admin's notice copy
/// do not.
#[sqlx::test]
async fn replaced_keys_and_through_follow_the_copy_rule(pool: PgPool) {
    use vc_server::security_events::notices::deliver;
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let (contact, _) = create_test_user(&pool).await;
    let cdev = first_phone(&app, contact).await;
    name_contact(&app, &o, contact).await;
    let (s, r) = call(
        &app,
        Method::POST,
        &format!("/api/me/recovery-contact-for/{user}/confirm"),
        &cdev.access_token,
        json!({}),
    )
    .await;
    assert!(s == 200 || s == 204, "{s} {r}");
    let k1 = add_phone(&app, &o, "Phone 1").await;
    let c1 = add_phone(&app, &k1, "Child 1").await;
    let k2 = reenrol_from(&app, &o, &k1, "Phone 2").await;
    remove_device(&app, &o, k2.row_id).await;
    let event: Uuid = sqlx::query_scalar(
        "SELECT id FROM security_events WHERE authenticator_id = $1
            AND event_type = 'authenticator_removed'",
    )
    .bind(k2.row_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    deliver(&app.state, &[event]).await.unwrap();
    let own = notice_copy(&pool, user, event).await;
    assert!(own.get("replaced_keys").is_some(), "{own}");
    assert_eq!(
        own["added_through"][0]["through"]["id"],
        json!(k1.row_id),
        "{own}"
    );
    for reader in [contact, admin] {
        let copy = notice_copy(&pool, reader, event).await;
        assert!(copy.get("replaced_keys").is_none(), "{copy}");
        assert!(copy.get("added_through").is_none(), "{copy}");
    }
    let token = super::helpers::create_elevated_session(&pool, &app.config, admin).await;
    let (s, list) = call(
        &app,
        Method::GET,
        &format!("/api/admin/security-events?user_id={user}"),
        &token,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{list}");
    let ev = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == json!(event))
        .expect("listed")
        .clone();
    assert!(ev["details"].get("replaced_keys").is_some(), "{ev}");
    assert_eq!(
        ev["details"]["added_through"][0]["through"]["id"],
        json!(k1.row_id),
        "{ev}"
    );
    let _ = c1;
}

/// A replaced key or a parent recorded in another account (wrong data)
/// names nothing.
#[sqlx::test]
async fn a_replaced_key_or_parent_of_another_account_names_nothing(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (u1, _) = create_test_user(&pool).await;
    let (u2, _) = create_test_user(&pool).await;
    let o = first_phone(&app, u1).await;
    let k = add_phone(&app, &o, "Phone").await;
    let x = first_phone(&app, u2).await;
    let xc = add_phone(&app, &x, "Their child").await;
    sqlx::query(
        "UPDATE approval_devices
            SET replaces_id = $2, added_by_type = 'key_device', added_by_id = $2
          WHERE id = $1",
    )
    .bind(k.row_id)
    .bind(x.row_id)
    .execute(&pool)
    .await
    .unwrap();
    remove_device(&app, &o, k.row_id).await;
    let d = removal_details_full(&pool, k.row_id).await;
    for key in [
        "replaced_keys",
        "added_through",
        "removed_was_added_through",
    ] {
        assert!(d.get(key).is_none(), "{key} in {d}");
    }
    assert_eq!(state(&pool, "approval_devices", xc.row_id).await, "active");
}

/// `kaiku-admin devices remove` prints a line for each factor, the
/// recovery contact and the sign-in providers set through the removed
/// phone, the replaced key and the parent of an entry.
#[sqlx::test]
async fn command_line_prints_every_named_line(pool: PgPool) {
    use fred::interfaces::KeysInterface;
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, name) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let k1 = add_phone(&app, &o, "Phone 1").await;
    let c1 = add_phone(&app, &k1, "Child 1").await;
    let a = reenrol_from(&app, &o, &k1, "Phone A").await;
    let (asid, atoken) = (a.session_id.unwrap(), a.access_token.clone());
    grant_step_up(&pool, asid, "password.set", "").await;
    let (s, r) = call(
        &app,
        Method::POST,
        "/auth/me/password",
        &atoken,
        json!({"new_password": "Gruener-Hase-4711-Teich"}),
    )
    .await;
    assert_eq!(s, 200, "{r}");
    grant_step_up(&pool, asid, "totp.set", "").await;
    let (s, setup) = call(&app, Method::POST, "/auth/mfa/setup", &atoken, json!({})).await;
    assert_eq!(s, 200, "{setup}");
    let totp = totp_for(setup["secret"].as_str().unwrap(), &name);
    let _: Result<(), _> = app
        .state
        .redis
        .del::<(), _>(format!("mfa:totp_step:{user}"))
        .await;
    let (s, r) = call(
        &app,
        Method::POST,
        "/auth/mfa/verify",
        &atoken,
        json!({"code": totp.generate_current().unwrap()}),
    )
    .await;
    assert_eq!(s, 200, "{r}");
    grant_step_up(&pool, asid, "recovery_codes.create", "").await;
    let (s, r) = call(
        &app,
        Method::POST,
        "/auth/recovery-codes",
        &atoken,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{r}");
    let (contact, contact_name) = create_test_user(&pool).await;
    name_contact(&app, &a, contact).await;
    link_step_up(&pool, user, &a, "github").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    linked(&pool, user, "github", "0 seconds").await;

    let ctx = vc_server::cli::CliCtx {
        db: app.pool.clone(),
        redis: app.state.redis.clone(),
        config: (*app.config).clone(),
    };
    let args: Vec<String> = ["devices", "remove", name.as_str(), &a.row_id.to_string()]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let cmd = vc_server::cli::Command::parse(&args).unwrap();
    let mut out = CliOut::default();
    vc_server::cli::run(&ctx, cmd, &mut out).await.unwrap();
    let text = out.0.join("\n");
    for want in [
        "The current password was set through it (".to_string(),
        "): set a new one.".to_string(),
        "The current authenticator app was set up through it (".to_string(),
        "The current recovery codes were created through it (".to_string(),
        "): create new ones.".to_string(),
        format!("The recovery contact was set through it: {contact_name} ({contact})."),
        "Sign-in providers that may have been linked through it:".to_string(),
        "  github  ".to_string(),
        format!(
            "It replaced an earlier key of the same install: 'Phone 1' {}",
            k1.row_id
        ),
        "What was added or set through that key is included.".to_string(),
        format!("key phone 'Child 1'  {}", c1.row_id),
        format!("(through key phone 'Phone 1' {})", k1.row_id),
        "It was itself added through key phone 'Pixel 8'".to_string(),
        "(still active).".to_string(),
    ] {
        assert!(text.contains(&want), "missing {want:?} in:\n{text}");
    }
    assert!(!text.contains("check it"), "{text}");
}

// ============================================================================
// What was set through an earlier key; the order of replaced keys
// ============================================================================

/// The contact, the password, the recovery codes and a sign-in provider set
/// through an earlier key the removed one replaced carry `by` = that key,
/// and the command line says so; the authenticator app set through the
/// removed key itself has no suffix. An entry with the same label as its
/// parent is told apart by the id in the suffix.
#[sqlx::test]
async fn what_was_set_through_an_earlier_key_names_that_key(pool: PgPool) {
    use fred::interfaces::KeysInterface;
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, name) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let k1 = add_phone(&app, &o, "Phone 1").await;
    let twin = add_phone(&app, &k1, "Phone 1").await;
    let (k1sid, k1token) = (k1.session_id.unwrap(), k1.access_token.clone());
    grant_step_up(&pool, k1sid, "password.set", "").await;
    let (s, r) = call(
        &app,
        Method::POST,
        "/auth/me/password",
        &k1token,
        json!({"new_password": "Gruener-Hase-4711-Teich"}),
    )
    .await;
    assert_eq!(s, 200, "{r}");
    grant_step_up(&pool, k1sid, "recovery_codes.create", "").await;
    let (s, r) = call(
        &app,
        Method::POST,
        "/auth/recovery-codes",
        &k1token,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{r}");
    let (contact, contact_name) = create_test_user(&pool).await;
    name_contact(&app, &k1, contact).await;
    link_step_up(&pool, user, &k1, "github").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let github = linked(&pool, user, "github", "0 seconds").await;
    // Another key claims Phone 1's install and replaces it.
    grant_step_up(&pool, o.session_id.unwrap(), "enrollment.issue", "").await;
    let (_, issued) = call(
        &app,
        Method::POST,
        "/auth/enrollments",
        &o.access_token,
        json!({}),
    )
    .await;
    let other_key = Phone {
        key: p256::ecdsa::SigningKey::random(&mut rand::rngs::OsRng),
        device_id: k1.device_id,
    };
    let k2 = claim_and_answer_phone(&app, &o, &issued, other_key, "Phone 2").await;
    // The authenticator app through the removed key itself.
    grant_step_up(&pool, k2.session_id.unwrap(), "totp.set", "").await;
    let (s, setup) = call(
        &app,
        Method::POST,
        "/auth/mfa/setup",
        &k2.access_token,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{setup}");
    let totp = totp_for(setup["secret"].as_str().unwrap(), &name);
    let _: Result<(), _> = app
        .state
        .redis
        .del::<(), _>(format!("mfa:totp_step:{user}"))
        .await;
    let (s, r) = call(
        &app,
        Method::POST,
        "/auth/mfa/verify",
        &k2.access_token,
        json!({"code": totp.generate_current().unwrap()}),
    )
    .await;
    assert_eq!(s, 200, "{r}");

    let ctx = vc_server::cli::CliCtx {
        db: app.pool.clone(),
        redis: app.state.redis.clone(),
        config: (*app.config).clone(),
    };
    let args: Vec<String> = ["devices", "remove", name.as_str(), &k2.row_id.to_string()]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let cmd = vc_server::cli::Command::parse(&args).unwrap();
    let mut out = CliOut::default();
    vc_server::cli::run(&ctx, cmd, &mut out).await.unwrap();

    let d = removal_details_full(&pool, k2.row_id).await;
    let earlier = by_device(k1.row_id, "Phone 1");
    assert_eq!(d["recovery_contact_set_through"]["by"], earlier, "{d}");
    assert_eq!(d["password_set_through"]["by"], earlier, "{d}");
    assert_eq!(d["recovery_codes_set_through"]["by"], earlier, "{d}");
    assert_eq!(
        d["maybe_identities_linked_through"],
        json!([{"id": github, "provider": "github", "by": earlier}]),
        "{d}"
    );
    assert_eq!(
        d["totp_set_through"]["by"],
        by_device(k2.row_id, "Phone 2"),
        "{d}"
    );

    let suffix = format!("(through key phone 'Phone 1' {})", k1.row_id);
    let line = |start: &str| -> String {
        out.0
            .iter()
            .find(|l| l.starts_with(start))
            .unwrap_or_else(|| panic!("{start:?} in {:?}", out.0))
            .clone()
    };
    for start in [
        "The recovery contact was set through it:",
        "The current password was set through it",
        "The current recovery codes were created through it",
        "  github  ",
    ] {
        assert!(line(start).ends_with(&suffix), "{}", line(start));
    }
    assert!(
        line("The recovery contact was set through it:")
            .contains(&format!("{contact_name} ({contact}).")),
        "{:?}",
        out.0
    );
    let app_line = line("The current authenticator app was set up through it");
    assert!(!app_line.contains("(through"), "{app_line}");
    // The twin label: the entry and its parent are both 'Phone 1'.
    let twin_line = line(&format!("  key phone 'Phone 1'  {}", twin.row_id));
    assert!(twin_line.ends_with(&suffix), "{twin_line}");
}

/// The same install set up three times (A, A1 replacing A, A2 replacing A1):
/// removing A2 lists A and A1, oldest first.
#[sqlx::test]
async fn replaced_keys_are_listed_oldest_first(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "A").await;
    let a1 = reenrol_from(&app, &o, &a, "A1").await;
    let a2 = reenrol_from(&app, &o, &a1, "A2").await;
    remove_device(&app, &o, a2.row_id).await;
    let d = removal_details_full(&pool, a2.row_id).await;
    let ids: Vec<Value> = d["replaced_keys"]
        .as_array()
        .expect("replaced_keys")
        .iter()
        .map(|k| k["id"].clone())
        .collect();
    assert_eq!(ids, vec![json!(a.row_id), json!(a1.row_id)], "{d}");
}

// ============================================================================
// `by` comes from the step-up the match rests on
// ============================================================================

/// The contact set through A; later the same contact is "set" again from C
/// (added through A): nothing changes, but C's step-up is recorded. The
/// removal of A names the contact with `by` = A (the step-up that set it);
/// the removal of C does not name it.
#[sqlx::test]
async fn contact_by_is_the_step_up_that_set_it(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Phone A").await;
    let c = add_phone(&app, &a, "Phone C").await;
    let (contact, _) = create_test_user(&pool).await;
    name_contact(&app, &a, contact).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    // The same contact again from C: its step-up is recorded, nothing changes.
    name_contact(&app, &c, contact).await;
    let steps: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM security_events
          WHERE subject_id = $1 AND event_type = 'step_up_action'
            AND details->>'action' = 'recovery_contact.set'",
    )
    .bind(user)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(steps, 2, "both step-ups are recorded");
    remove_device(&app, &o, c.row_id).await;
    let d = removal_details(&pool, c.row_id).await;
    assert!(d.get("recovery_contact_set_through").is_none(), "{d}");
    remove_device(&app, &o, a.row_id).await;
    let d = removal_details(&pool, a.row_id).await;
    assert_eq!(
        d["recovery_contact_set_through"]["by"],
        by_device(a.row_id, "Phone A"),
        "{d}"
    );
}

/// Two link step-ups of the tree for the same provider (A's, then C's, C
/// added through A) before the link: `by` names the later one.
#[sqlx::test]
async fn identity_by_is_the_newest_link_step_up_of_the_tree(pool: PgPool) {
    let app = TestApp::with_passkeys(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let o = first_phone(&app, user).await;
    let a = add_phone(&app, &o, "Phone A").await;
    let c = add_phone(&app, &a, "Phone C").await;
    link_step_up(&pool, user, &a, "github").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    link_step_up(&pool, user, &c, "github").await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    let github = linked(&pool, user, "github", "0 seconds").await;
    remove_device(&app, &o, a.row_id).await;
    let d = removal_details(&pool, a.row_id).await;
    assert_eq!(
        d["maybe_identities_linked_through"],
        json!([{"id": github, "provider": "github", "by": by_device(c.row_id, "Phone C")}]),
        "{d}"
    );
}
