//! The first account of a server: a new server starts with registration
//! closed, the first account needs the one-time setup code, and a first
//! sign-in through single sign-on never becomes the administrator.
//!
//! Run with: `cargo test --test integration first_account`

use axum::body::Body;
use axum::http::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;
use vc_server::setup::code as setup_code;

use super::helpers::login::peer_request;
use super::helpers::migrations::{apply_from, apply_until};
use super::helpers::{body_to_json_lenient, create_test_user, TestApp};
use super::oidc_mock::{callback_response, client, fresh, issue, setup};

/// The migration that closes registration on new servers.
const FIRST_RUN_CLOSED: i64 = 20_261_127_000_300;

async fn set_policy(pool: &PgPool, policy: &str) {
    sqlx::query(
        "INSERT INTO server_config (key, value) VALUES ('registration_policy', to_jsonb($1::text))
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .bind(policy)
    .execute(pool)
    .await
    .unwrap();
}

async fn policy(pool: &PgPool) -> String {
    sqlx::query_scalar("SELECT value #>> '{}' FROM server_config WHERE key = 'registration_policy'")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn accounts(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE NOT is_system")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn is_admin(pool: &PgPool, username: &str) -> bool {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM system_admins a JOIN users u ON u.id = a.user_id
                        WHERE u.username = $1)",
    )
    .bind(username)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// Register natively; returns `(status, body)`.
async fn register(app: &TestApp, body: Value) -> (u16, Value) {
    let req = peer_request(Method::POST, "/auth/register")
        .header("Content-Type", "application/json")
        .header("X-Kaiku-Client", "android")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.oneshot(req).await;
    let status = resp.status().as_u16();
    (status, body_to_json_lenient(resp).await)
}

async fn settings(app: &TestApp) -> Value {
    let req = TestApp::request(Method::GET, "/api/settings")
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 200);
    body_to_json_lenient(resp).await
}

fn refused(status: u16, body: &Value) -> (u16, Option<&str>) {
    (status, body["error"].as_str())
}

// ---------------------------------------------------------------------------
// Migration
// ---------------------------------------------------------------------------

#[sqlx::test(migrations = false)]
async fn fresh_server_policy_is_closed(pool: PgPool) {
    apply_until(&pool, FIRST_RUN_CLOSED).await;
    assert_eq!(policy(&pool).await, "open", "the old default");
    apply_from(&pool, FIRST_RUN_CLOSED).await;
    assert_eq!(policy(&pool).await, "closed");
}

#[sqlx::test(migrations = false)]
async fn existing_server_policy_unchanged(pool: PgPool) {
    apply_until(&pool, FIRST_RUN_CLOSED).await;
    sqlx::query("INSERT INTO users (username, display_name) VALUES ('alice', 'Alice')")
        .execute(&pool)
        .await
        .unwrap();
    apply_from(&pool, FIRST_RUN_CLOSED).await;
    assert_eq!(
        policy(&pool).await,
        "open",
        "a server with an account keeps its policy"
    );
}

#[sqlx::test(migrations = false)]
async fn completed_setup_keeps_its_policy_without_accounts(pool: PgPool) {
    apply_until(&pool, FIRST_RUN_CLOSED).await;
    sqlx::query("UPDATE server_config SET value = 'true'::jsonb WHERE key = 'setup_complete'")
        .execute(&pool)
        .await
        .unwrap();
    apply_from(&pool, FIRST_RUN_CLOSED).await;
    assert_eq!(
        policy(&pool).await,
        "open",
        "a set-up server keeps its policy"
    );
}

// ---------------------------------------------------------------------------
// Registration without a valid code
// ---------------------------------------------------------------------------

#[sqlx::test]
async fn fresh_register_without_code_is_403(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    // Even an open policy does not let the first account in without the code.
    set_policy(&pool, "open").await;
    let (s, body) = register(&app, json!({"username": "erster"})).await;
    assert_eq!(
        refused(s, &body),
        (403, Some("SETUP_CODE_REQUIRED")),
        "{body}"
    );
    assert_eq!(accounts(&pool).await, 0);
}

#[sqlx::test]
async fn fresh_register_with_wrong_code_is_403(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    set_policy(&pool, "open").await;
    let (s, body) = register(
        &app,
        json!({"username": "erster", "setup_code": "AAAA-BBBB-CCCC-DDDD-EEEE"}),
    )
    .await;
    assert_eq!(
        refused(s, &body),
        (403, Some("SETUP_CODE_REQUIRED")),
        "{body}"
    );
    assert_eq!(accounts(&pool).await, 0);
}

// ---------------------------------------------------------------------------
// Registration with the code
// ---------------------------------------------------------------------------

/// A new code, as the server makes it at start or the CLI does.
pub(super) async fn new_code(app: &TestApp) -> String {
    let mut conn = app.pool.acquire().await.unwrap();
    let (code, _) = setup_code::issue(&mut conn, app.config.auth_hmac_key.as_bytes())
        .await
        .unwrap();
    code.display()
}

async fn stored_code(pool: &PgPool) -> Value {
    sqlx::query_scalar("SELECT value FROM server_config WHERE key = 'setup_code'")
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn fresh_register_with_code_gets_admin_and_clears_code(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    assert_eq!(policy(&pool).await, "closed", "a new server starts closed");
    let code = new_code(&app).await;
    // Typed by a person: lower case and without dashes is fine.
    let typed = code.replace('-', "").to_lowercase();
    let (s, body) = register(&app, json!({"username": "erster", "setup_code": typed})).await;
    assert_eq!(s, 201, "{body}");
    assert!(is_admin(&pool, "erster").await);
    assert_eq!(stored_code(&pool).await, Value::Null, "the code is used up");
    assert_eq!(policy(&pool).await, "closed", "the policy is untouched");
    // The same code does not make a second account.
    let (s, body) = register(&app, json!({"username": "zweiter", "setup_code": code})).await;
    assert_eq!(
        refused(s, &body),
        (403, Some("REGISTRATION_DISABLED")),
        "{body}"
    );
}

#[sqlx::test]
async fn expired_code_refused(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let code = new_code(&app).await;
    sqlx::query(
        "UPDATE server_config
            SET value = jsonb_set(value, '{expires_at}', to_jsonb(NOW() - INTERVAL '1 minute'))
          WHERE key = 'setup_code'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (s, body) = register(&app, json!({"username": "erster", "setup_code": code})).await;
    assert_eq!(
        refused(s, &body),
        (403, Some("SETUP_CODE_REQUIRED")),
        "{body}"
    );
    assert_eq!(accounts(&pool).await, 0);
}

#[sqlx::test]
async fn a_new_code_replaces_the_old_one(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let old = new_code(&app).await;
    let new = new_code(&app).await;
    let (s, body) = register(&app, json!({"username": "erster", "setup_code": old})).await;
    assert_eq!(
        refused(s, &body),
        (403, Some("SETUP_CODE_REQUIRED")),
        "{body}"
    );
    let (s, body) = register(&app, json!({"username": "erster", "setup_code": new})).await;
    assert_eq!(s, 201, "{body}");
}

#[sqlx::test]
async fn second_register_ignores_code(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let code = new_code(&app).await;
    let (s, body) = register(&app, json!({"username": "erster", "setup_code": code})).await;
    assert_eq!(s, 201, "{body}");
    // Closed (the new default): refused, with or without a code.
    let fresh_code = "AAAA-BBBB-CCCC-DDDD-EEEE";
    let (s, body) = register(
        &app,
        json!({"username": "zweiter", "setup_code": fresh_code}),
    )
    .await;
    assert_eq!(
        refused(s, &body),
        (403, Some("REGISTRATION_DISABLED")),
        "{body}"
    );
    // Open: an ordinary account, never an admin.
    set_policy(&pool, "open").await;
    let (s, body) = register(
        &app,
        json!({"username": "zweiter", "setup_code": fresh_code}),
    )
    .await;
    assert_eq!(s, 201, "{body}");
    assert!(!is_admin(&pool, "zweiter").await);
}

#[sqlx::test]
async fn all_users_deleted_requires_code_again(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    set_policy(&pool, "open").await;
    create_test_user(&pool).await;
    sqlx::query("UPDATE server_config SET value = 'true'::jsonb WHERE key = 'setup_complete'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM users WHERE NOT is_system")
        .execute(&pool)
        .await
        .unwrap();
    let (s, body) = register(&app, json!({"username": "neu"})).await;
    assert_eq!(
        refused(s, &body),
        (403, Some("SETUP_CODE_REQUIRED")),
        "{body}"
    );
    assert_eq!(settings(&app).await["setup_code_required"], json!(true));
    let code = new_code(&app).await;
    let (s, body) = register(&app, json!({"username": "neu", "setup_code": code})).await;
    assert_eq!(s, 201, "{body}");
    assert!(is_admin(&pool, "neu").await);
}

#[sqlx::test]
async fn two_first_registrations_at_once_make_one_admin(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    set_policy(&pool, "closed").await;
    let code = new_code(&app).await;
    let a = register(&app, json!({"username": "erste", "setup_code": code}));
    let b = register(&app, json!({"username": "zweite", "setup_code": code}));
    let ((sa, ba), (sb, bb)) = tokio::join!(a, b);
    let mut statuses = [sa, sb];
    statuses.sort_unstable();
    assert_eq!(statuses, [201, 403], "{ba} {bb}");
    assert_eq!(accounts(&pool).await, 1);
    let admins: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM system_admins")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(admins, 1);
    assert_eq!(stored_code(&pool).await, Value::Null);
}

#[sqlx::test]
async fn a_failed_registration_does_not_use_the_code_up(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let code = new_code(&app).await;
    // Refused by validation after the code was checked.
    let (s, body) = register(
        &app,
        json!({"username": "erster", "password": "short", "setup_code": code}),
    )
    .await;
    assert_eq!(s, 400, "{body}");
    // A database error inside the registration transaction.
    sqlx::raw_sql(
        "CREATE FUNCTION refuse_insert() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'refused'; END $$;
         CREATE TRIGGER refuse_insert BEFORE INSERT ON registration_tickets
         FOR EACH ROW EXECUTE FUNCTION refuse_insert();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (s, body) = register(&app, json!({"username": "erster", "setup_code": code})).await;
    assert_eq!(s, 500, "{body}");
    assert_eq!(accounts(&pool).await, 0);
    sqlx::query("DROP TRIGGER refuse_insert ON registration_tickets")
        .execute(&pool)
        .await
        .unwrap();
    // The code still works.
    let (s, body) = register(&app, json!({"username": "erster", "setup_code": code})).await;
    assert_eq!(s, 201, "{body}");
    assert!(is_admin(&pool, "erster").await);
}

// ---------------------------------------------------------------------------
// Server start
// ---------------------------------------------------------------------------

#[sqlx::test]
async fn start_makes_a_code_only_without_accounts(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let key = app.config.auth_hmac_key.as_bytes();
    assert!(setup_code::issue_at_start(&pool, key).await.unwrap());
    assert!(stored_code(&pool).await.is_object());
}

#[sqlx::test]
async fn nothing_is_generated_when_an_account_exists(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    create_test_user(&pool).await;
    let key = app.config.auth_hmac_key.as_bytes();
    assert!(!setup_code::issue_at_start(&pool, key).await.unwrap());
    assert_eq!(stored_code(&pool).await, Value::Null);
}

// ---------------------------------------------------------------------------
// Settings
// ---------------------------------------------------------------------------

#[sqlx::test]
async fn settings_say_when_a_setup_code_is_required(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    assert_eq!(settings(&app).await["setup_code_required"], json!(true));
    create_test_user(&pool).await;
    assert_eq!(settings(&app).await["setup_code_required"], json!(false));
}

// ---------------------------------------------------------------------------
// Single sign-on
// ---------------------------------------------------------------------------

async fn sso_sign_in(ctx: &super::oidc_mock::Ctx, sub: &str) -> (u16, String) {
    let resp = client()
        .get(format!(
            "{}/auth/oidc/authorize/{}",
            ctx.server.url, ctx.slug
        ))
        .send()
        .await
        .expect("authorize");
    assert_eq!(resp.status().as_u16(), 307);
    let url = resp.headers()["location"].to_str().unwrap().to_string();
    issue(ctx, fresh(sub));
    let resp = callback_response(&url).await;
    let status = resp.status().as_u16();
    (status, resp.text().await.unwrap())
}

#[sqlx::test]
async fn oidc_first_user_refused(pool: PgPool) {
    let ctx = setup(&pool).await;
    set_policy(&pool, "open").await;
    let (status, body) = sso_sign_in(&ctx, "sub-first").await;
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("REGISTRATION_DISABLED"), "{body}");
    assert_eq!(accounts(&pool).await, 0, "no account was created");
    let admins: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM system_admins")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(admins, 0);
}

#[sqlx::test]
async fn oidc_new_user_is_never_admin(pool: PgPool) {
    let ctx = setup(&pool).await;
    set_policy(&pool, "open").await;
    create_test_user(&pool).await;
    let (status, body) = sso_sign_in(&ctx, "sub-second").await;
    assert_eq!(status, 200, "{body}");
    let created: Uuid = sqlx::query_scalar(
        "SELECT user_id FROM user_identities WHERE provider_slug = $1 AND subject = 'sub-second'",
    )
    .bind(&ctx.slug)
    .fetch_one(&pool)
    .await
    .unwrap();
    let admin: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM system_admins WHERE user_id = $1)")
            .bind(created)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        !admin,
        "a sign-in through single sign-on grants no admin rights"
    );
}
