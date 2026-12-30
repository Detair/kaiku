//! Password checks run in a fixed number at a time (`auth::kdf`), recovery
//! codes need none, and starting an account request has its own limit.
//!
//! The gate is process-wide, so these tests need one process per test.
//! Run with: `cargo nextest run -p vc-server -E 'test(/kdf_bounds/)'`

use axum::body::Body;
use axum::http::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;
use vc_server::auth::kdf::{self, test_hooks, Lane};
use vc_server::ratelimit::account::{AccountLimiter, CounterKey};
use vc_server::ratelimit::{RateLimitConfig, RateLimiter};

use super::account_requests::{admin_with_device, bootstrap_user, PASSWORD};
use super::helpers::login::{password_user, peer_request};
use super::helpers::{
    body_to_json_lenient, create_bot_application, create_test_user, spawn_test_server, TestApp,
};

/// The default gate: four places, two of them for request starts.
const SHARE: usize = kdf::DEFAULT_CONCURRENCY / 2;

struct Answer {
    status: u16,
    retry_after: Option<String>,
    body: Value,
}

impl Answer {
    fn error(&self) -> Option<&str> {
        self.body["error"].as_str()
    }

    fn assert_busy(&self) {
        assert_eq!(
            (self.status, self.error(), self.retry_after.as_deref()),
            (503, Some("SERVICE_UNAVAILABLE"), Some("2")),
            "{}",
            self.body
        );
    }
}

async fn post(router: &axum::Router, uri: &str, body: &Value) -> Answer {
    let req = peer_request(Method::POST, uri)
        .header("Content-Type", "application/json")
        .header("X-Kaiku-Client", "android")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = tower::ServiceExt::oneshot(router.clone(), req)
        .await
        .expect("router");
    Answer {
        status: resp.status().as_u16(),
        retry_after: resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string),
        body: body_to_json_lenient(resp).await,
    }
}

const START: &str = "/auth/account-requests";

fn recovery(name: &str, code: &str) -> Value {
    json!({"username": name, "purpose": "recovery", "recovery_code": code,
           "second": {"type": "password", "password": PASSWORD}, "lost": "none"})
}

fn bootstrap(name: &str) -> Value {
    json!({"username": name, "purpose": "bootstrap",
           "first": {"type": "password", "password": PASSWORD}, "totp_code": "000000"})
}

fn login(name: &str) -> Value {
    // The S256 challenge a native client sends (43 characters).
    json!({"username": name, "password": "not-the-password",
           "client_challenge": "A".repeat(43)})
}

async fn counted(app: &TestApp, name: &str) -> i64 {
    AccountLimiter::new(&app.state.redis)
        .read(&CounterKey::password(name))
        .await
        .unwrap()
        .0
}

fn unknown_name() -> String {
    format!("nobody_{}", &Uuid::new_v4().simple().to_string()[..12])
}

/// An account with a password and recovery codes, and a canceller.
async fn account_with_codes(app: &TestApp) -> (Uuid, String, Vec<String>) {
    admin_with_device(app).await;
    let (user, name) = password_user(&app.pool, PASSWORD).await;
    let ctx = vc_server::auth::ctx::AuthCtx::from(&app.state);
    let mut tx = app.pool.begin().await.unwrap();
    let codes = vc_server::auth::recovery_codes::replace_tx(&mut tx, &ctx, user)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    (user, name, codes)
}

/// Send `bodies` at the same time, with `/health` in between.
async fn burst(app: &TestApp, bodies: Vec<Value>) -> Vec<Answer> {
    let mut starts = tokio::task::JoinSet::new();
    for body in bodies {
        let router = app.router.clone();
        starts.spawn(async move { post(&router, START, &body).await });
    }
    let health = app
        .oneshot(
            TestApp::request(Method::GET, "/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(health.status(), 200);
    starts.join_all().await
}

#[sqlx::test]
async fn sixty_recovery_starts_at_once_answer_and_hash_nothing(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (_, name, _) = account_with_codes(&app).await;
    let before = test_hooks::stats().started;
    let bodies = (0..60)
        .map(|i| match i % 3 {
            0 => recovery(&name, "AAAAA-AAAAA-AAA"),
            1 => recovery(&unknown_name(), "AAAAA-AAAAA-AAA"),
            _ => recovery(&name, "not a code"),
        })
        .collect();
    for a in burst(&app, bodies).await {
        assert!(matches!(a.status, 401 | 503), "{}: {}", a.status, a.body);
    }
    let stats = test_hooks::stats();
    assert!(stats.peak_request_start <= SHARE, "{stats:?}");
    assert_eq!(
        stats.started, before,
        "a wrong code costs no password check"
    );
}

#[sqlx::test]
async fn sixty_password_starts_at_once_keep_to_their_share(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (_, name, _) = bootstrap_user(&app).await;
    let bodies = (0..60)
        .map(|i| bootstrap(&if i == 0 { name.clone() } else { unknown_name() }))
        .collect();
    let answers = burst(&app, bodies).await;
    for a in &answers {
        match a.status {
            401 => assert_eq!(a.error(), Some("INVALID_CREDENTIALS")),
            _ => a.assert_busy(),
        }
    }
    assert!(answers.iter().any(|a| a.status == 401));
    let stats = test_hooks::stats();
    assert!((1..=SHARE).contains(&stats.peak_request_start), "{stats:?}");
    assert_eq!(stats.running, 0, "{stats:?}");
}

#[sqlx::test]
async fn a_busy_server_answers_every_name_alike_and_counts_no_try(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (_, known, _) = bootstrap_user(&app).await;
    let unknown = unknown_name();
    let started = test_hooks::stats().started;
    let all = test_hooks::occupy_all().await;
    for (uri, body) in [
        ("/auth/login", login as fn(&str) -> Value),
        (START, bootstrap),
    ] {
        let (known_body, unknown_body) = (body(&known), body(&unknown));
        let (a, b) = tokio::join!(
            post(&app.router, uri, &known_body),
            post(&app.router, uri, &unknown_body)
        );
        a.assert_busy();
        b.assert_busy();
        assert_eq!(a.body, b.body, "{uri}");
    }
    assert_eq!(test_hooks::stats().started, started);
    assert_eq!(
        (counted(&app, &known).await, counted(&app, &unknown).await),
        (0, 0),
        "a try that was not checked is not counted"
    );
    drop(all);
    for name in [&known, &unknown] {
        let a = post(&app.router, "/auth/login", &login(name)).await;
        assert_eq!((a.status, a.error()), (401, Some("INVALID_CREDENTIALS")));
        assert_eq!(counted(&app, name).await, 1);
    }
}

#[sqlx::test]
async fn a_busy_server_leaves_the_recovery_code_unused(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name, codes) = account_with_codes(&app).await;
    let all = test_hooks::occupy_all().await;
    let a = post(&app.router, START, &recovery(&name, &codes[0])).await;
    a.assert_busy();
    let left = || vc_server::auth::recovery_codes::left(&pool, user);
    assert_eq!(left().await.unwrap(), 10);
    assert_eq!(counted(&app, &name).await, 0);
    assert_eq!(starts_counted(&pool, user).await, 0);
    drop(all);
    // The same code still starts a request.
    let typed = codes[0].to_lowercase();
    let a = post(&app.router, START, &recovery(&name, &typed)).await;
    assert_eq!(a.status, 201, "{}", a.body);
    assert_eq!(left().await.unwrap(), 9);
}

#[sqlx::test]
async fn a_malformed_code_is_refused_without_work_for_every_name(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, known, codes) = account_with_codes(&app).await;
    let unknown = unknown_name();
    let started = test_hooks::stats().started;
    // No place is free, and none is needed.
    let _all = test_hooks::occupy_all().await;
    let long = format!("{}A", codes[0]);
    for code in ["", "ABCDE-FGHIJ-KL", "ABCDE-FGHIJ-KL0", long.as_str()] {
        let a = post(&app.router, START, &recovery(&known, code)).await;
        let b = post(&app.router, START, &recovery(&unknown, code)).await;
        assert_eq!((a.status, a.error()), (401, Some("INVALID_CREDENTIALS")));
        assert_eq!((a.status, a.body), (b.status, b.body), "{code}");
    }
    assert_eq!(test_hooks::stats().started, started);
    assert_eq!(
        vc_server::auth::recovery_codes::left(&pool, user)
            .await
            .unwrap(),
        10
    );
}

/// A code belongs to one account and one server key.
#[sqlx::test]
async fn a_code_of_another_account_or_key_is_unknown(pool: PgPool) {
    use vc_server::auth::recovery_codes::find;
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, _, codes) = account_with_codes(&app).await;
    let (other, _) = create_test_user(&pool).await;
    let key = app.config.auth_hmac_key.as_bytes();
    assert!(find(&pool, key, user, &codes[0]).await.unwrap().is_some());
    assert_eq!(find(&pool, key, other, &codes[0]).await.unwrap(), None);
    assert_eq!(find(&pool, &[1; 32], user, &codes[0]).await.unwrap(), None);
}

async fn wait_for_waiting(n: usize) {
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while test_hooks::waiting() != n {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the callers wait");
}

/// Every field of a name's password counter.
async fn counter_fields(app: &TestApp, name: &str) -> std::collections::BTreeMap<String, String> {
    use fred::interfaces::HashesInterface;
    app.state
        .redis
        .hgetall(CounterKey::password(name).redis_key())
        .await
        .unwrap()
}

async fn starts_counted(pool: &PgPool, user: Uuid) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM account_request_starts WHERE user_id = $1")
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Five wrong passwords, the delay over: a busy answer starts no new delay,
/// so the next real try is checked.
#[sqlx::test]
async fn a_busy_answer_leaves_count_and_delay_as_they_were(pool: PgPool) {
    use fred::interfaces::HashesInterface;
    let app = TestApp::with_pool(pool.clone()).await;
    let past = (chrono::Utc::now().timestamp() - 5).to_string();
    for (uri, body) in [
        ("/auth/login", login as fn(&str) -> Value),
        (START, bootstrap),
        (START, |name| recovery(name, "AAAAA-AAAAA-AAA")),
    ] {
        let name = unknown_name();
        let _: i64 = app
            .state
            .redis
            .hset(
                CounterKey::password(&name).redis_key(),
                vec![("count", "5"), ("next", past.as_str())],
            )
            .await
            .unwrap();
        let before = counter_fields(&app, &name).await;
        let all = test_hooks::occupy_all().await;
        post(&app.router, uri, &body(&name)).await.assert_busy();
        assert_eq!(counter_fields(&app, &name).await, before, "{uri}");
        drop(all);
        let a = post(&app.router, uri, &body(&name)).await;
        assert_eq!((a.status, a.error()), (401, Some("INVALID_CREDENTIALS")));
    }
}

#[sqlx::test]
async fn parallel_busy_tries_of_one_name_count_nothing(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    for (uri, body) in [
        ("/auth/login", login as fn(&str) -> Value),
        (START, bootstrap),
    ] {
        let name = unknown_name();
        let body = body(&name);
        let all = test_hooks::occupy_all().await;
        let (a, b) = tokio::join!(post(&app.router, uri, &body), post(&app.router, uri, &body));
        a.assert_busy();
        b.assert_busy();
        assert!(counter_fields(&app, &name).await.is_empty(), "{uri}");
        drop(all);
    }
}

#[sqlx::test]
async fn a_caller_that_leaves_while_waiting_counts_nothing(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let started = test_hooks::stats().started;
    for (uri, body) in [
        ("/auth/login", login as fn(&str) -> Value),
        (START, bootstrap),
    ] {
        let name = unknown_name();
        let all = test_hooks::occupy_all().await;
        let caller = tokio::spawn({
            let (router, body) = (app.router.clone(), body(&name));
            async move { post(&router, uri, &body).await }
        });
        wait_for_waiting(1).await;
        caller.abort();
        assert!(caller.await.is_err_and(|e| e.is_cancelled()));
        assert_eq!(test_hooks::waiting(), 0);
        assert!(counter_fields(&app, &name).await.is_empty(), "{uri}");
        drop(all);
        // Every place is free again.
        drop(test_hooks::occupy_all().await);
    }
    assert_eq!(test_hooks::stats().started, started);
}

/// A name whose delay runs is told so at once and does not wait for a place.
#[sqlx::test]
async fn a_delayed_name_does_not_wait_for_a_place(pool: PgPool) {
    use fred::interfaces::HashesInterface;
    let app = TestApp::with_pool(pool.clone()).await;
    let name = unknown_name();
    let next = (chrono::Utc::now().timestamp() + 60).to_string();
    let _: i64 = app
        .state
        .redis
        .hset(
            CounterKey::password(&name).redis_key(),
            vec![("count", "5"), ("next", next.as_str())],
        )
        .await
        .unwrap();
    let before = counter_fields(&app, &name).await;
    let _all = test_hooks::occupy_all().await;
    for (uri, body) in [
        ("/auth/login", login(&name)),
        (START, bootstrap(&name)),
        (START, recovery(&name, "AAAAA-AAAAA-AAA")),
    ] {
        let a = post(&app.router, uri, &body).await;
        assert_eq!((a.status, a.error()), (429, Some("TOO_MANY_ATTEMPTS")));
        assert!(a.retry_after.is_some());
    }
    assert_eq!(counter_fields(&app, &name).await, before);
}

/// While the places for request starts are taken, a recovery with a password
/// is busy for a right and a wrong code and for every name alike; other
/// second factors need no place, and sign-in goes on.
#[sqlx::test]
async fn a_busy_recovery_says_nothing_about_the_code(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name, codes) = account_with_codes(&app).await;
    let mut share = Vec::new();
    for _ in 0..SHARE {
        share.push(kdf::admit(Lane::RequestStart).await.unwrap());
    }
    let (right, wrong, unknown) = (
        recovery(&name, &codes[0]),
        recovery(&name, "AAAAA-AAAAA-AAA"),
        recovery(&unknown_name(), "AAAAA-AAAAA-AAA"),
    );
    let (a, b, c) = tokio::join!(
        post(&app.router, START, &right),
        post(&app.router, START, &wrong),
        post(&app.router, START, &unknown)
    );
    for answer in [&a, &b, &c] {
        answer.assert_busy();
        assert_eq!(answer.body, a.body);
    }
    let left = || vc_server::auth::recovery_codes::left(&pool, user);
    assert_eq!(left().await.unwrap(), 10);
    assert_eq!(starts_counted(&pool, user).await, 0);
    assert_eq!(counted(&app, &name).await, 0);

    let mut totp = wrong.clone();
    totp["second"] = json!({"type": "totp", "code": "000000"});
    assert_eq!(post(&app.router, START, &totp).await.status, 401);
    assert_eq!(
        post(&app.router, "/auth/login", &login(&name)).await.status,
        401
    );

    drop(share);
    // A wrong code gives its place back without a check.
    let started = test_hooks::stats().started;
    for _ in 0..=SHARE {
        assert_eq!(post(&app.router, START, &wrong).await.status, 401);
    }
    assert_eq!(test_hooks::stats().started, started);
    let a = post(&app.router, START, &right).await;
    assert_eq!(a.status, 201, "{}", a.body);
}

/// The app's router with the default limits per address.
async fn limited_router(app: &TestApp) -> axum::Router {
    let mut limiter = RateLimiter::new(
        app.state.redis.clone(),
        RateLimitConfig {
            redis_key_prefix: format!("test:rl:{}", Uuid::new_v4()),
            ..RateLimitConfig::default()
        },
    );
    limiter.init().await.unwrap();
    let mut state = app.state.clone();
    state.rate_limiter = Some(limiter);
    vc_server::api::create_router(state)
}

#[sqlx::test]
async fn the_sixth_start_in_a_minute_is_refused(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let router = limited_router(&app).await;
    let body = recovery(&unknown_name(), "AAAAA-AAAAA-AAA");
    for i in 1..=5 {
        let a = post(&router, START, &body).await;
        assert_eq!(a.status, 401, "start {i}: {}", a.body);
    }
    let a = post(&router, START, &body).await;
    assert_eq!((a.status, a.error()), (429, Some("TOO_MANY_ATTEMPTS")));
    assert!(a.retry_after.is_some());
    // The routes of a started request keep the wider limit.
    let req = peer_request(Method::GET, "/auth/account-requests/current")
        .body(Body::empty())
        .unwrap();
    let resp = tower::ServiceExt::oneshot(router, req).await.unwrap();
    assert_eq!(resp.status(), 404);
}

/// The answer to a bot gateway handshake: status and `Retry-After`.
async fn gateway(addr: std::net::SocketAddr, token: &str) -> (u16, Option<String>) {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::Error;
    let mut req = format!("ws://{addr}/api/gateway/bot")
        .into_client_request()
        .unwrap();
    req.headers_mut()
        .insert("Authorization", format!("Bot {token}").parse().unwrap());
    match tokio_tungstenite::connect_async(req).await {
        Ok(_) => (101, None),
        Err(Error::Http(resp)) => (
            resp.status().as_u16(),
            resp.headers()
                .get("retry-after")
                .map(|v| v.to_str().unwrap().to_string()),
        ),
        Err(e) => panic!("unexpected handshake error: {e}"),
    }
}

#[sqlx::test]
async fn the_bot_gateway_checks_tokens_in_the_same_places(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (owner, _) = create_test_user(&pool).await;
    let (app_id, bot, token) = create_bot_application(&pool, owner).await;
    sqlx::query("UPDATE bot_applications SET token_hash = $2 WHERE id = $1")
        .bind(app_id)
        .bind(vc_server::auth::hash_password(&token).unwrap())
        .execute(&pool)
        .await
        .unwrap();
    let server = spawn_test_server(app.router.clone()).await;
    let started = test_hooks::stats().started;
    assert_eq!(gateway(server.addr, &token).await.0, 101);
    let wrong = format!("{bot}.wrong_secret");
    assert_eq!(gateway(server.addr, &wrong).await.0, 401);
    assert_eq!(test_hooks::stats().started, started + 2);

    let _all = test_hooks::occupy_all().await;
    assert_eq!(
        gateway(server.addr, &token).await,
        (503, Some("2".to_string()))
    );
}
