//! The first account of a server: a new server starts with registration
//! closed, the first account needs the one-time setup code, and a sign-in
//! through single sign-on never creates an account.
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

/// Bot accounts are no persons, here as everywhere: a server never set up
/// with only the system account and a bot starts closed.
#[sqlx::test(migrations = false)]
async fn a_server_with_only_a_bot_starts_closed(pool: PgPool) {
    apply_until(&pool, FIRST_RUN_CLOSED).await;
    sqlx::query(
        "INSERT INTO users (username, display_name, is_bot, bot_owner_id)
         VALUES ('robo', 'Robo', true, $1)",
    )
    .bind(vc_server::system_account::SYSTEM_USER_ID)
    .execute(&pool)
    .await
    .unwrap();
    apply_from(&pool, FIRST_RUN_CLOSED).await;
    assert_eq!(policy(&pool).await, "closed");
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
    let mut answers = [refused(sa, &ba), refused(sb, &bb)];
    answers.sort_unstable();
    // The one that did not become the first account is decided by the
    // policy (closed), never refused for the code.
    assert_eq!(
        answers,
        [(201, None), (403, Some("REGISTRATION_DISABLED"))],
        "{ba} {bb}"
    );
    assert_eq!(accounts(&pool).await, 1);
    let admins: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM system_admins")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(admins, 1);
    assert_eq!(stored_code(&pool).await, Value::Null);
}

/// A registration with the right code on an empty server, while another one
/// becomes the first account: the other commits between this request's
/// first look at the database and its look at the code. The request must
/// see one state, so the policy decides it (as for any registration after
/// the first account), never `SETUP_CODE_REQUIRED`.
///
/// A table lock on `server_config` (in this test's own database) holds the
/// request at its first read of the stored code; the lock holder then
/// commits what a first account commits. The lock is held only until the
/// request is seen waiting (at most a few seconds, else the test fails).
async fn a_registration_while_the_first_account_commits(
    policy: &str,
    pool: PgPool,
) -> (u16, Value) {
    let app = TestApp::with_pool(pool.clone()).await;
    set_policy(&pool, policy).await;
    let code = new_code(&app).await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE server_config IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let reg = register(&app, json!({"username": "zweite", "setup_code": code}));
    let first = async {
        // Wait until the registration waits for the lock.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let waiting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                                 WHERE datname = current_database()
                                   AND wait_event_type = 'Lock'
                                   AND query LIKE '%server_config%')",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            if waiting {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the registration never waited for the lock"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // What the first account commits: the person, the admin role, the
        // code cleared.
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username, display_name) VALUES ('erste', 'Erste') RETURNING id",
        )
        .fetch_one(&mut *holder)
        .await
        .unwrap();
        sqlx::query("INSERT INTO system_admins (user_id, granted_by) VALUES ($1, $1)")
            .bind(id)
            .execute(&mut *holder)
            .await
            .unwrap();
        setup_code::clear(&mut holder).await.unwrap();
        holder.commit().await.unwrap();
    };
    let (answer, ()) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(reg, first)
    })
    .await
    .expect("the registration finished");
    assert!(!is_admin(&pool, "zweite").await);
    answer
}

#[sqlx::test]
async fn a_registration_while_the_first_account_commits_open_is_an_ordinary_account(pool: PgPool) {
    let (s, body) = a_registration_while_the_first_account_commits("open", pool).await;
    assert_eq!(s, 201, "{body}");
}

#[sqlx::test]
async fn a_registration_while_the_first_account_commits_closed_is_registration_disabled(
    pool: PgPool,
) {
    let (s, body) = a_registration_while_the_first_account_commits("closed", pool).await;
    assert_eq!(
        refused(s, &body),
        (403, Some("REGISTRATION_DISABLED")),
        "{body}"
    );
}

/// Two registrations with the right code at once, on a server whose pool
/// has a single connection: the one that waits at the setup lock reads the
/// policy through its own transaction, so it never waits for a second
/// connection. One becomes the first account, the other gets the policy's
/// answer; none gets a server error.
async fn two_with_the_code_on_a_pool_of_one(policy: &str, pool: PgPool) -> Vec<(u16, Value)> {
    set_policy(&pool, policy).await;
    let one = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(2))
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let app = TestApp::with_pool(one).await;
    let code = new_code(&app).await;
    let a = register(&app, json!({"username": "erste", "setup_code": code}));
    let b = register(&app, json!({"username": "zweite", "setup_code": code}));
    let (a, b) = tokio::join!(a, b);
    let admins: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM system_admins")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(admins, 1);
    let mut answers = vec![a, b];
    answers.sort_by_key(|(s, _)| *s);
    answers
}

#[sqlx::test]
async fn two_with_the_code_on_a_pool_of_one_closed(pool: PgPool) {
    let answers = two_with_the_code_on_a_pool_of_one("closed", pool).await;
    let got: Vec<_> = answers.iter().map(|(s, b)| refused(*s, b)).collect();
    assert_eq!(
        got,
        [(201, None), (403, Some("REGISTRATION_DISABLED"))],
        "{answers:?}"
    );
}

#[sqlx::test]
async fn two_with_the_code_on_a_pool_of_one_open(pool: PgPool) {
    let answers = two_with_the_code_on_a_pool_of_one("open", pool).await;
    let got: Vec<_> = answers.iter().map(|(s, _)| *s).collect();
    assert_eq!(got, [201, 201], "{answers:?}");
}

/// After the first account, an ordinary registration with a password on a
/// server whose pool has a single connection: the early policy check gives
/// its connection back before the password hashing and the transaction, so
/// the registration is answered by the policy, never with a server error.
async fn an_ordinary_registration_on_a_pool_of_one(policy: &str, pool: PgPool) -> (u16, Value) {
    set_policy(&pool, policy).await;
    let one = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(std::time::Duration::from_secs(2))
        .connect_with((*pool.connect_options()).clone())
        .await
        .unwrap();
    let app = TestApp::with_pool(one).await;
    let code = new_code(&app).await;
    let (s, body) = register(&app, json!({"username": "erste", "setup_code": code})).await;
    assert_eq!(s, 201, "{body}");
    register(
        &app,
        json!({"username": "zweite", "password": "a-long-enough-pass-1"}),
    )
    .await
}

#[sqlx::test]
async fn an_ordinary_registration_on_a_pool_of_one_open(pool: PgPool) {
    let (s, body) = an_ordinary_registration_on_a_pool_of_one("open", pool.clone()).await;
    assert_eq!(s, 201, "{body}");
    assert!(!is_admin(&pool, "zweite").await);
}

#[sqlx::test]
async fn an_ordinary_registration_on_a_pool_of_one_closed(pool: PgPool) {
    let (s, body) = an_ordinary_registration_on_a_pool_of_one("closed", pool).await;
    assert_eq!(
        refused(s, &body),
        (403, Some("REGISTRATION_DISABLED")),
        "{body}"
    );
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

/// A registration without a code passed the pre-check while an account
/// existed, then waits at the lock while the last account is deleted: under
/// the lock it is the first account, so it needs the code (the one refusal),
/// and never becomes the admin.
#[sqlx::test]
async fn the_last_account_deleted_while_a_registration_waits_needs_the_code(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    set_policy(&pool, "open").await;
    create_test_user(&pool).await;
    let mut holder = pool.begin().await.unwrap();
    sqlx::query("SELECT value FROM server_config WHERE key = 'setup_complete' FOR UPDATE")
        .execute(&mut *holder)
        .await
        .unwrap();
    let reg = register(&app, json!({"username": "spaet"}));
    let del = async move {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        sqlx::query("DELETE FROM users WHERE NOT is_system")
            .execute(&mut *holder)
            .await
            .unwrap();
        holder.commit().await.unwrap();
    };
    let ((s, body), ()) = tokio::join!(reg, del);
    assert_eq!(
        refused(s, &body),
        (403, Some("SETUP_CODE_REQUIRED")),
        "{body}"
    );
    assert!(!is_admin(&pool, "spaet").await);
    assert_eq!(accounts(&pool).await, 0);
}

// ---------------------------------------------------------------------------
// Server start
// ---------------------------------------------------------------------------

#[sqlx::test]
async fn start_makes_a_code_only_without_accounts(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let key = app.config.auth_hmac_key.as_bytes();
    let mut out = Vec::new();
    assert!(setup_code::issue_at_start(&pool, key, &mut out)
        .await
        .unwrap());
    assert!(stored_code(&pool).await.is_object());
    let code = code_in(&out);
    let (s, body) = register(&app, json!({"username": "erster", "setup_code": code})).await;
    assert_eq!(s, 201, "{body}");
}

#[sqlx::test]
async fn nothing_is_generated_when_an_account_exists(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    create_test_user(&pool).await;
    let key = app.config.auth_hmac_key.as_bytes();
    let mut out = Vec::new();
    assert!(!setup_code::issue_at_start(&pool, key, &mut out)
        .await
        .unwrap());
    assert_eq!(stored_code(&pool).await, Value::Null);
    assert!(out.is_empty(), "no line with accounts");
}

/// The code from a console line (`XXXX-XXXX-XXXX-XXXX-XXXX`).
fn code_in(out: &[u8]) -> String {
    let text = String::from_utf8(out.to_vec()).unwrap();
    let line: Value = serde_json::from_str(text.trim()).unwrap_or_else(|e| panic!("{e}: {text}"));
    assert_eq!(line["level"], "WARN", "{text}");
    let message = line["fields"]["message"].as_str().unwrap().to_string();
    assert!(
        message.starts_with("First account: enter the server setup code "),
        "{message}"
    );
    message
        .split_whitespace()
        .find(|w| w.len() == 24 && w.matches('-').count() == 4)
        .unwrap_or_else(|| panic!("no code in {message}"))
        .to_string()
}

/// Records the message of every event that passes the filter, as any log
/// layer or exporter would see it.
#[derive(Clone, Default)]
struct SeenEvents(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SeenEvents {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct V(String);
        impl tracing::field::Visit for V {
            fn record_debug(&mut self, _: &tracing::field::Field, v: &dyn std::fmt::Debug) {
                self.0.push_str(&format!("{v:?} "));
            }
        }
        let mut v = V(String::new());
        event.record(&mut v);
        self.0.lock().unwrap().push(v.0);
    }
}

/// The start line is on standard output with the default log filter of a
/// default installation, with a filter that lets nothing through, and it
/// never reaches the stored log or anything else that sees log events (the
/// `trace` filter lets every event through, whatever its target).
#[sqlx::test]
async fn the_code_line_shows_under_the_default_log_filter(pool: PgPool) {
    use tracing_subscriber::layer::SubscriberExt as _;
    let app = TestApp::with_pool(pool.clone()).await;
    let default_filter = vc_server::config::Config::default_for_test()
        .observability
        .log_level;
    assert_eq!(
        default_filter, "vc_server=info",
        "the default of a default installation"
    );
    for filter in [default_filter.as_str(), "off", "trace"] {
        let seen = SeenEvents::default();
        let (tx, mut stored) = tokio::sync::mpsc::channel(64);
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(filter))
            .with(vc_server::observability::ingestion::NativeLogLayer::new(tx))
            .with(seen.clone());
        let guard = tracing::subscriber::set_default(subscriber);
        let mut out = Vec::new();
        let made = setup_code::issue_at_start(&pool, app.config.auth_hmac_key.as_bytes(), &mut out)
            .await
            .unwrap();
        drop(guard);
        assert!(made);
        let code = code_in(&out);
        let bare = code.replace('-', "");
        for event in seen.0.lock().unwrap().iter() {
            assert!(
                !event.contains(&code) && !event.contains(&bare),
                "{filter}: {event}"
            );
        }
        while let Ok(row) = stored.try_recv() {
            assert!(
                !row.message.contains(&code),
                "{filter}: stored {}",
                row.message
            );
        }
    }
}

/// The clean-up removes a first account that bound nothing: the server has
/// no account again, and the minute sweep makes a new code at once.
#[sqlx::test]
async fn the_clean_up_of_an_unbound_first_account_brings_a_new_code(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let old = new_code(&app).await;
    let (s, body) = register(&app, json!({"username": "erster", "setup_code": old})).await;
    assert_eq!(s, 201, "{body}");
    assert_eq!(stored_code(&pool).await, Value::Null);
    sqlx::query(
        "UPDATE registration_tickets
            SET created_at = NOW() - INTERVAL '31 minutes', expires_at = NOW() - INTERVAL '1 minute'",
    )
    .execute(&pool)
    .await
    .unwrap();
    vc_server::auth::timers::run_once(&app.state).await.unwrap();
    assert_eq!(
        accounts(&pool).await,
        0,
        "the unbound first account is gone"
    );
    assert!(stored_code(&pool).await.is_object(), "a new code exists");
    let (s, body) = register(&app, json!({"username": "erster", "setup_code": old})).await;
    assert_eq!(
        refused(s, &body),
        (403, Some("SETUP_CODE_REQUIRED")),
        "{body}"
    );
}

/// The sweep's step writes the line, and its code works; it makes nothing
/// while a valid code exists or an account exists.
#[sqlx::test]
async fn a_server_without_account_and_code_gets_a_new_code(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let key = app.config.auth_hmac_key.as_bytes();
    let mut out = Vec::new();
    assert!(setup_code::ensure_code(&pool, key, &mut out).await.unwrap());
    let code = code_in(&out);
    // A valid code exists: nothing new.
    let mut again = Vec::new();
    assert!(!setup_code::ensure_code(&pool, key, &mut again)
        .await
        .unwrap());
    assert!(again.is_empty());
    // An expired code is replaced.
    sqlx::query(
        "UPDATE server_config
            SET value = jsonb_set(value, '{expires_at}', to_jsonb(NOW() - INTERVAL '1 minute'))
          WHERE key = 'setup_code'",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mut renewed = Vec::new();
    assert!(setup_code::ensure_code(&pool, key, &mut renewed)
        .await
        .unwrap());
    let code = {
        let new = code_in(&renewed);
        assert_ne!(new, code);
        new
    };
    let (s, body) = register(&app, json!({"username": "erster", "setup_code": code})).await;
    assert_eq!(s, 201, "{body}");
    assert!(is_admin(&pool, "erster").await);
    // With an account: nothing.
    let mut none = Vec::new();
    assert!(!setup_code::ensure_code(&pool, key, &mut none)
        .await
        .unwrap());
    assert!(none.is_empty());
    assert_eq!(stored_code(&pool).await, Value::Null);
}

/// Bot accounts are no persons: a server with only bots left gets its first
/// admin with the code.
#[sqlx::test]
async fn only_bots_left_needs_the_code_and_it_works(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    set_policy(&pool, "open").await;
    // A bot needs an owner, and the owner's deletion takes the bot with it; a
    // bot owned by the system account outlives every person.
    sqlx::query(
        "INSERT INTO users (username, display_name, is_bot, bot_owner_id)
         VALUES ('robo', 'Robo', true, $1)",
    )
    .bind(vc_server::system_account::SYSTEM_USER_ID)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(settings(&app).await["setup_code_required"], json!(true));
    let (s, body) = register(&app, json!({"username": "erster"})).await;
    assert_eq!(
        refused(s, &body),
        (403, Some("SETUP_CODE_REQUIRED")),
        "{body}"
    );
    let code = new_code(&app).await;
    let (s, body) = register(&app, json!({"username": "erster", "setup_code": code})).await;
    assert_eq!(s, 201, "{body}");
    assert!(is_admin(&pool, "erster").await);
}

async fn local_accounts(pool: &PgPool, on: bool) {
    let mut methods = vc_server::db::get_auth_methods_allowed(pool).await.unwrap();
    methods.local = on;
    vc_server::db::set_auth_methods_allowed(pool, &methods, None)
        .await
        .unwrap();
}

/// The code is the operator's proof: it works with local accounts switched
/// off; without it the one refusal, which says nothing about the switch.
#[sqlx::test]
async fn local_accounts_off_still_take_the_first_account_with_the_code(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    local_accounts(&pool, false).await;
    let (s, body) = register(&app, json!({"username": "erster"})).await;
    assert_eq!(
        refused(s, &body),
        (403, Some("SETUP_CODE_REQUIRED")),
        "{body}"
    );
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
    let code = new_code(&app).await;
    let (s, body) = register(&app, json!({"username": "erster", "setup_code": code})).await;
    assert_eq!(s, 201, "{body}");
    assert!(is_admin(&pool, "erster").await);
}

/// With an account, the switch works as before.
#[sqlx::test]
async fn local_accounts_off_with_accounts_refuse_as_before(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    set_policy(&pool, "open").await;
    create_test_user(&pool).await;
    local_accounts(&pool, false).await;
    let (s, body) = register(&app, json!({"username": "zweiter"})).await;
    assert_eq!(
        refused(s, &body),
        (403, Some("AUTH_METHOD_DISABLED")),
        "{body}"
    );
}

/// An admin closes registration, or switches local accounts off, while a
/// registration is on its way: the registration reads both again in its own
/// transaction and creates nothing.
#[sqlx::test]
async fn a_registration_sees_switches_changed_meanwhile(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    create_test_user(&pool).await;
    for (switch, answer) in [
        ("policy", "REGISTRATION_DISABLED"),
        ("local", "AUTH_METHOD_DISABLED"),
    ] {
        set_policy(&pool, "open").await;
        local_accounts(&pool, true).await;
        // The registration passes its first check and then waits here.
        let mut holder = pool.begin().await.unwrap();
        sqlx::query("SELECT value FROM server_config WHERE key = 'setup_complete' FOR UPDATE")
            .execute(&mut *holder)
            .await
            .unwrap();
        let username = format!("spaet_{switch}");
        let ((s, body), ()) = tokio::join!(register(&app, json!({"username": username})), async {
            super::helpers::wait_for_lock_waiters(&pool, 1).await;
            if switch == "policy" {
                set_policy(&pool, "closed").await;
            } else {
                local_accounts(&pool, false).await;
            }
            holder.commit().await.unwrap();
        });
        assert_eq!(refused(s, &body), (403, Some(answer)), "{body}");
        let made: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE username = $1")
            .bind(&username)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(made, 0, "{switch}");
    }
}

/// A writer that, at the moment of the write, asks a second connection
/// whether the stored code has already changed from `before`: a printed code
/// must already be committed.
struct CommittedCheck {
    ask: std::sync::mpsc::Sender<std::sync::mpsc::Sender<Value>>,
    before: Value,
    out: Vec<u8>,
    committed_at_write: Option<bool>,
}

impl std::io::Write for CommittedCheck {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.committed_at_write.is_none() {
            let (reply, answer) = std::sync::mpsc::channel();
            self.ask.send(reply).unwrap();
            let seen = answer.recv().unwrap();
            self.committed_at_write = Some(seen.is_object() && seen != self.before);
        }
        self.out.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A second connection on its own thread and runtime that answers with the
/// stored code value.
fn second_connection(pool: &PgPool) -> std::sync::mpsc::Sender<std::sync::mpsc::Sender<Value>> {
    let options = (*pool.connect_options()).clone();
    let (ask, asked) = std::sync::mpsc::channel::<std::sync::mpsc::Sender<Value>>();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let other = sqlx::postgres::PgPoolOptions::new()
                .max_connections(1)
                .connect_with(options)
                .await
                .unwrap();
            while let Ok(reply) = asked.recv() {
                let v: Value =
                    sqlx::query_scalar("SELECT value FROM server_config WHERE key = 'setup_code'")
                        .fetch_one(&other)
                        .await
                        .unwrap();
                let _ = reply.send(v);
            }
        });
    });
    ask
}

/// The line is written only after the code is committed, at start and in
/// the renewal.
#[sqlx::test]
async fn the_code_line_is_written_after_the_commit(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let key = app.config.auth_hmac_key.as_bytes();
    let ask = second_connection(&pool);

    let mut start = CommittedCheck {
        ask: ask.clone(),
        before: stored_code(&pool).await,
        out: Vec::new(),
        committed_at_write: None,
    };
    assert!(setup_code::issue_at_start(&pool, key, &mut start)
        .await
        .unwrap());
    assert_eq!(
        start.committed_at_write,
        Some(true),
        "start: written before the commit"
    );
    code_in(&start.out);

    setup_code::clear(&mut pool.acquire().await.unwrap())
        .await
        .unwrap();
    let mut renewal = CommittedCheck {
        ask,
        before: Value::Null,
        out: Vec::new(),
        committed_at_write: None,
    };
    assert!(setup_code::ensure_code(&pool, key, &mut renewal)
        .await
        .unwrap());
    assert_eq!(
        renewal.committed_at_write,
        Some(true),
        "renewal: written before the commit"
    );
    code_in(&renewal.out);
}

/// Only a bot account (besides the system account) exists: a sign-in
/// through single sign-on is refused as on a server without accounts.
#[sqlx::test]
async fn oidc_with_only_a_bot_left_is_refused(pool: PgPool) {
    let ctx = setup(&pool).await;
    set_policy(&pool, "open").await;
    sqlx::query(
        "INSERT INTO users (username, display_name, is_bot, bot_owner_id)
         VALUES ('robo', 'Robo', true, $1)",
    )
    .bind(vc_server::system_account::SYSTEM_USER_ID)
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = sso_sign_in(&ctx, "sub-after-bot").await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("OIDC_ACCOUNT_NOT_FOUND"), "{body}");
    let persons: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM users WHERE NOT is_system AND NOT is_bot")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(persons, 0, "no account was created");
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
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("OIDC_ACCOUNT_NOT_FOUND"), "{body}");
    assert_eq!(accounts(&pool).await, 0, "no account was created");
    let admins: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM system_admins")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(admins, 0);
}

/// A sign-in through a provider creates no account, whatever the policy:
/// an unknown identity gets the reason and nothing is stored.
#[sqlx::test]
async fn oidc_unknown_identity_creates_no_account(pool: PgPool) {
    let ctx = setup(&pool).await;
    create_test_user(&pool).await;
    for policy in ["open", "closed"] {
        set_policy(&pool, policy).await;
        let before = accounts(&pool).await;
        let (status, body) = sso_sign_in(&ctx, "sub-second").await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"type\":\"oidc-callback\""), "{body}");
        assert!(
            body.contains("\"error\":\"OIDC_ACCOUNT_NOT_FOUND\""),
            "{body}"
        );
        assert_eq!(accounts(&pool).await, before, "{policy}");
        let identities: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_identities")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(identities, 0, "{policy}");
        let attempts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM login_attempts")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(attempts, 0, "{policy}");
    }
}
