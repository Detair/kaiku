//! Self-service recovery (F6) with recovery codes.
//!
//! Run with: `cargo test --test integration recovery_requests`

use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;

use super::account_requests::{admin_with_device, post, PASSWORD};
use super::enrollments::{claim_own, Phone};
use super::helpers::approvals::KeyDeviceFixture;
use super::helpers::login::{enable_totp, password_user};
use super::helpers::TestApp;

/// An account with a password, TOTP and fresh recovery codes, plus an admin
/// with a key phone as the canceller.
async fn account(app: &TestApp) -> (Uuid, String, totp_rs::Totp, Vec<String>) {
    admin_with_device(app).await;
    let (user, name) = password_user(&app.pool, PASSWORD).await;
    let totp = enable_totp(&app.pool, &app.config, user, &name).await;
    let ctx = vc_server::auth::ctx::AuthCtx::from(&app.state);
    let mut tx = app.pool.begin().await.unwrap();
    let codes = vc_server::auth::recovery_codes::replace_tx(&mut tx, &ctx, user)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    (user, name, totp, codes)
}

async fn start(app: &TestApp, name: &str, code: &str, second: Value, lost: &str) -> (u16, Value) {
    post(
        app,
        "/auth/account-requests",
        None,
        &[("X-Kaiku-Client", "android")],
        json!({"username": name, "purpose": "recovery", "recovery_code": code,
               "second": second, "lost": lost}),
    )
    .await
}

async fn codes_left(pool: &PgPool, user: Uuid) -> i64 {
    let mut conn = pool.acquire().await.unwrap();
    vc_server::auth::recovery_codes::left_conn(&mut conn, user)
        .await
        .unwrap()
}

async fn forget_totp_step(app: &TestApp, user: Uuid) {
    use fred::interfaces::KeysInterface;
    let _: Result<(), _> = app
        .state
        .redis
        .del::<(), _>(format!("mfa:totp_step:{user}"))
        .await;
}

#[sqlx::test]
async fn recovery_code_is_checked_first(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name, _, _) = account(&app).await;
    let (s1, b1) = start(
        &app,
        &name,
        "AAAAA-AAAAA-AAA",
        json!({"type": "password", "password": PASSWORD}),
        "none",
    )
    .await;
    let (s2, b2) = start(
        &app,
        "no_such_user_x",
        "AAAAA-AAAAA-AAA",
        json!({"type": "password", "password": PASSWORD}),
        "none",
    )
    .await;
    assert_eq!(
        (s1, &b1["error"]),
        (401, &json!("INVALID_CREDENTIALS")),
        "{b1}"
    );
    assert_eq!((s1, b1), (s2, b2), "the same answer as an unknown user");
    assert_eq!(codes_left(&pool, user).await, 10);
    let starts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM account_request_starts WHERE user_id = $1")
            .bind(user)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(starts, 0, "nothing counted per account");
}

#[sqlx::test]
async fn valid_code_is_consumed_when_the_second_factor_fails(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name, _, codes) = account(&app).await;
    let (s, b) = start(
        &app,
        &name,
        &codes[0],
        json!({"type": "password", "password": "not-the-password"}),
        "none",
    )
    .await;
    assert_eq!(
        (s, b["error"].as_str(), b["recovery_codes_left"].as_i64()),
        (401, Some("REQUEST_FACTOR_INVALID"), Some(9)),
        "{b}"
    );
    assert_eq!(codes_left(&pool, user).await, 9);
}

#[sqlx::test]
async fn totp_counts_in_any_state(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name, totp, codes) = account(&app).await;
    sqlx::query("UPDATE users SET totp_state = 'throttled' WHERE id = $1")
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    forget_totp_step(&app, user).await;
    let (s, b) = start(
        &app,
        &name,
        &codes[0],
        json!({"type": "totp", "code": totp.generate_current().to_string()}),
        "none",
    )
    .await;
    assert_eq!(s, 201, "{b}");
    assert_eq!(b["request"]["purpose"], "recovery");
    assert!(b["request_secret"].as_str().is_some());
}

#[sqlx::test]
async fn password_must_be_active(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name, _, codes) = account(&app).await;
    sqlx::query("UPDATE users SET password_state = 'compromised' WHERE id = $1")
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    let (s, b) = start(
        &app,
        &name,
        &codes[0],
        json!({"type": "password", "password": PASSWORD}),
        "none",
    )
    .await;
    assert_eq!(
        (s, b["error"].as_str()),
        (401, Some("REQUEST_FACTOR_INVALID")),
        "{b}"
    );
}

#[sqlx::test]
async fn start_budget_is_three_per_delay_period(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name, _, codes) = account(&app).await;
    for code in &codes[..3] {
        let (s, _) = start(
            &app,
            &name,
            code,
            json!({"type": "password", "password": "wrong-one"}),
            "none",
        )
        .await;
        assert_eq!(s, 401);
    }
    assert_eq!(codes_left(&pool, user).await, 7);
    // The 4th: refused before any code is consumed.
    let (s, b) = start(
        &app,
        &name,
        &codes[3],
        json!({"type": "password", "password": PASSWORD}),
        "none",
    )
    .await;
    assert_eq!(
        (s, b["error"].as_str()),
        (401, Some("INVALID_CREDENTIALS")),
        "{b}"
    );
    assert_eq!(codes_left(&pool, user).await, 7);
}

/// Codex r3 (5a): two starts with one code at once give one request; the
/// other gets the neutral answer and consumes nothing more.
#[sqlx::test]
async fn one_code_used_twice_at_once_starts_one_request(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name, _, codes) = account(&app).await;
    let second = json!({"type": "password", "password": PASSWORD});
    let ((s1, b1), (s2, b2)) = tokio::join!(
        start(&app, &name, &codes[0], second.clone(), "none"),
        start(&app, &name, &codes[0], second.clone(), "none")
    );
    let mut statuses = [s1, s2];
    statuses.sort_unstable();
    assert_eq!(statuses, [201, 401], "{b1} {b2}");
    let refused = if s1 == 401 { &b1 } else { &b2 };
    assert_eq!(refused["error"], "INVALID_CREDENTIALS", "{refused}");
    let used: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM recovery_codes WHERE user_id = $1 AND used_at IS NOT NULL",
    )
    .bind(user)
    .fetch_one(&pool)
    .await
    .unwrap();
    let starts: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM account_request_starts WHERE user_id = $1")
            .bind(user)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((used, starts), (1, 1));
}

/// Codex r3 (5a): a code found before a renewal is not consumed after it.
#[sqlx::test]
async fn a_found_code_of_an_old_generation_is_not_consumed(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, _, _, codes) = account(&app).await;
    let find = |code: String| {
        let pool = pool.clone();
        let key = *app.config.auth_hmac_key.as_bytes();
        async move {
            vc_server::auth::recovery_codes::find(&pool, &key, user, &code)
                .await
                .unwrap()
                .unwrap()
        }
    };
    let (current_id, current_gen) = find(codes[1].clone()).await;
    let (old_id, old_gen) = find(codes[0].clone()).await;
    let mut tx = pool.begin().await.unwrap();
    assert!(
        vc_server::auth::recovery_codes::consume_id_tx(&mut tx, user, current_id, current_gen)
            .await
            .unwrap(),
        "the control: a current code is consumed"
    );
    sqlx::query(
        "UPDATE users SET recovery_codes_generation = recovery_codes_generation + 1 WHERE id = $1",
    )
    .bind(user)
    .execute(&mut *tx)
    .await
    .unwrap();
    assert!(
        !vc_server::auth::recovery_codes::consume_id_tx(&mut tx, user, old_id, old_gen)
            .await
            .unwrap(),
        "a bumped generation consumes nothing"
    );
    let used: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT used_at FROM recovery_codes WHERE id = $1")
            .bind(old_id)
            .fetch_one(&mut *tx)
            .await
            .unwrap();
    assert!(used.is_none());
}

#[sqlx::test]
async fn all_key_devices_are_named_lost(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name, _, codes) = account(&app).await;
    let a = KeyDeviceFixture::insert(&pool, &app.config, user, "active").await;
    let b = KeyDeviceFixture::insert(&pool, &app.config, user, "active").await;
    let (s, body) = start(
        &app,
        &name,
        &codes[0],
        json!({"type": "password", "password": PASSWORD}),
        "all_key_devices",
    )
    .await;
    assert_eq!(s, 201, "{body}");
    assert_eq!(body["request"]["lost_key_devices"], 2);
    let lost: Vec<Uuid> = sqlx::query_scalar(
        "SELECT unnest(lost_device_ids) FROM account_requests WHERE user_id = $1",
    )
    .bind(user)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(lost.contains(&a.row_id) && lost.contains(&b.row_id));
}

#[sqlx::test]
async fn works_while_the_password_path_is_closed(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name, totp, codes) = account(&app).await;
    sqlx::query("UPDATE users SET password_state = 'throttled' WHERE id = $1")
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    forget_totp_step(&app, user).await;
    let (s, b) = start(
        &app,
        &name,
        &codes[0],
        json!({"type": "totp", "code": totp.generate_current().to_string()}),
        "none",
    )
    .await;
    assert_eq!(s, 201, "{b}");
}

/// Local accounts switched off close signing in with a password, not a
/// recovery that uses the password as its second factor.
#[sqlx::test]
async fn password_factor_works_with_local_accounts_off(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (_, name, _, codes) = account(&app).await;
    let mut methods = vc_server::db::get_auth_methods_allowed(&pool)
        .await
        .unwrap();
    methods.local = false;
    vc_server::db::set_auth_methods_allowed(&pool, &methods, None)
        .await
        .unwrap();
    let (s, b) = start(
        &app,
        &name,
        &codes[0],
        json!({"type": "password", "password": PASSWORD}),
        "none",
    )
    .await;
    assert_eq!(s, 201, "{b}");
}

#[sqlx::test]
async fn full_recovery_to_a_new_phone(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name, _, codes) = account(&app).await;
    let (s, b) = start(
        &app,
        &name,
        &codes[0],
        json!({"type": "password", "password": PASSWORD}),
        "none",
    )
    .await;
    assert_eq!(s, 201, "{b}");
    let secret = b["request_secret"].as_str().unwrap().to_string();
    let id: Uuid = b["request"]["id"].as_str().unwrap().parse().unwrap();
    sqlx::query("UPDATE account_requests SET ready_at = NOW() - INTERVAL '1 second' WHERE id = $1")
        .bind(id)
        .execute(&pool)
        .await
        .unwrap();
    vc_server::auth::timers::run_once(&app.state).await.unwrap();
    let hdr = [("X-Kaiku-Request-Secret", secret.as_str())];
    let (s, issued) = post(
        &app,
        "/auth/account-requests/current/enrollments",
        None,
        &hdr,
        json!({}),
    )
    .await;
    assert_eq!(s, 201, "{issued}");
    let phone = Phone::new();
    let (s, own) = claim_own(
        &app,
        issued["setup_token"].as_str().unwrap(),
        &phone,
        ("X-Kaiku-Request-Secret", &secret),
    )
    .await;
    assert_eq!(
        (s, own["authenticator_state"].as_str()),
        (201, Some("pending")),
        "{own}"
    );
    let (s, done) = post(
        &app,
        "/auth/account-requests/current/finish",
        None,
        &hdr,
        json!({}),
    )
    .await;
    assert_eq!(s, 200, "{done}");
    assert_eq!(done["recovery_codes"].as_array().unwrap().len(), 10);
    // The new phone signs in.
    let (s, c) = post(
        &app,
        "/auth/device-login/challenge",
        None,
        &[],
        json!({"user_id": user, "device_id": phone.device_id}),
    )
    .await;
    assert_eq!(s, 201, "{c}");
}

// ---------------------------------------------------------------------------
// A fresh OIDC sign-in as the second factor (C27)
// ---------------------------------------------------------------------------

mod oidc_factor {
    use serde_json::{json, Value};
    use sqlx::PgPool;
    use uuid::Uuid;

    use super::super::helpers::approvals::KeyDeviceFixture;
    use super::super::helpers::{create_test_user, make_admin};
    use super::super::oidc_mock::{
        callback_response, client, create_user, form_fields, fresh, issue, link, query_of, setup,
        Ctx, NextToken, PASSWORD,
    };

    /// An OIDC-linked account with one recovery code, and an admin canceller.
    async fn account(ctx: &Ctx, sub: &str) -> (Uuid, String, Vec<String>) {
        let (admin, _) = create_test_user(&ctx.pool).await;
        make_admin(&ctx.pool, admin).await;
        KeyDeviceFixture::insert(&ctx.pool, &ctx.config, admin, "active").await;
        let user = create_user(&ctx.pool, true).await;
        link(ctx, user, sub).await;
        let (shown, hashes) =
            vc_server::auth::recovery_codes::generate(ctx.config.auth_hmac_key.as_bytes(), user);
        for h in &hashes[..3] {
            sqlx::query(
                "INSERT INTO recovery_codes (id, user_id, generation, code_hash)
                 SELECT gen_random_uuid(), $1, recovery_codes_generation, $2 FROM users WHERE id = $1",
            )
            .bind(user)
            .bind(h.as_slice())
            .execute(&ctx.pool)
            .await
            .unwrap();
        }
        let name: String = sqlx::query_scalar("SELECT username FROM users WHERE id = $1")
            .bind(user)
            .fetch_one(&ctx.pool)
            .await
            .unwrap();
        (user, name, shown[..3].to_vec())
    }

    async fn authorize(ctx: &Ctx, desktop: Option<Value>) -> Value {
        let mut req = client().post(format!(
            "{}/auth/account-requests/oidc/authorize/{}",
            ctx.server.url, ctx.slug
        ));
        if let Some(body) = desktop {
            req = req.header("x-kaiku-client", "desktop").json(&body);
        }
        let resp = req.send().await.expect("authorize");
        assert_eq!(resp.status().as_u16(), 200);
        resp.json().await.expect("json")
    }

    /// The `oidc_code` the browser popup page posts to its opener.
    fn posted_code(html: &str) -> String {
        let v: Value = serde_json::from_str(
            html.split("postMessage(")
                .nth(1)
                .and_then(|r| r.split(", window.location.origin").next())
                .expect("postMessage payload"),
        )
        .expect("payload json");
        assert_eq!(v["type"], "oidc-request-callback", "{v}");
        v["oidc_code"].as_str().expect("oidc_code").to_string()
    }

    async fn start(ctx: &Ctx, name: &str, code: &str, second: Value) -> (u16, Value) {
        let resp = client()
            .post(format!("{}/auth/account-requests", ctx.server.url))
            .header("x-kaiku-client", "android")
            .json(
                &json!({"username": name, "purpose": "recovery", "recovery_code": code,
                          "second": second, "lost": "none"}),
            )
            .send()
            .await
            .expect("start");
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap_or(Value::Null))
    }

    #[sqlx::test]
    async fn fresh_oidc_is_a_factor(pool: PgPool) {
        let ctx = setup(&pool).await;
        let (_, name, codes) = account(&ctx, "sub-fresh").await;
        let code = codes[0].clone();
        let answer = authorize(&ctx, None).await;
        let url = answer["url"].as_str().unwrap();
        let params = query_of(url);
        assert_eq!(params.get("prompt").map(String::as_str), Some("login"));
        assert_eq!(params.get("max_age").map(String::as_str), Some("0"));
        issue(&ctx, fresh("sub-fresh"));
        let html = callback_response(url).await.text().await.unwrap();
        let oidc_code = posted_code(&html);
        let (s, b) = start(
            &ctx,
            &name,
            &code,
            json!({"type": "oidc", "oidc_code": oidc_code}),
        )
        .await;
        assert_eq!(s, 201, "{b}");
        assert!(b["request"]["factors"]
            .as_array()
            .unwrap()
            .contains(&json!("oidc")));
    }

    #[sqlx::test]
    async fn stale_oidc_is_refused(pool: PgPool) {
        let ctx = setup(&pool).await;
        let (_, name, codes) = account(&ctx, "sub-stale").await;
        let code = codes[0].clone();
        let answer = authorize(&ctx, None).await;
        let url = answer["url"].as_str().unwrap();
        let mut stale = fresh("sub-stale");
        stale.auth_time = Some(chrono::Utc::now().timestamp() - 600);
        issue(&ctx, stale);
        let html = callback_response(url).await.text().await.unwrap();
        // A stale sign-in yields no code, or one that is refused.
        let second = html
            .contains("\"oidc_code\"")
            .then(|| posted_code(&html))
            .unwrap_or_else(|| "nothing".into());
        let (s, b) = start(
            &ctx,
            &name,
            &code,
            json!({"type": "oidc", "oidc_code": second}),
        )
        .await;
        assert_eq!(
            (s, b["error"].as_str()),
            (401, Some("REQUEST_FACTOR_INVALID")),
            "{b}"
        );
        let _ = NextToken::default;
    }

    #[sqlx::test]
    async fn desktop_gets_url_and_flow_id_and_needs_the_verifier(pool: PgPool) {
        let ctx = setup(&pool).await;
        let (_, name, codes) = account(&ctx, "sub-desk").await;
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
        let answer = authorize(
            &ctx,
            Some(json!({"loopback_port": 50123,
                        "callback_path": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                        "client_challenge": challenge})),
        )
        .await;
        let flow_id = answer["flow_id"].as_str().expect("flow_id").to_string();
        issue(&ctx, fresh("sub-desk"));
        let html = callback_response(answer["url"].as_str().unwrap())
            .await
            .text()
            .await
            .unwrap();
        let fields = form_fields(&html);
        assert_eq!(fields.get("flow_id"), Some(&flow_id));
        let oidc_code = fields.get("code").expect("code").clone();
        // Without the verifier: refused (the code is spent).
        let (s, b) = start(
            &ctx,
            &name,
            &codes[0],
            json!({"type": "oidc", "oidc_code": oidc_code}),
        )
        .await;
        assert_eq!(
            (s, b["error"].as_str()),
            (401, Some("REQUEST_FACTOR_INVALID")),
            "{b}"
        );
        // A new flow with the verifier.
        let answer = authorize(
            &ctx,
            Some(json!({"loopback_port": 50123,
                        "callback_path": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                        "client_challenge": challenge})),
        )
        .await;
        issue(&ctx, fresh("sub-desk"));
        let html = callback_response(answer["url"].as_str().unwrap())
            .await
            .text()
            .await
            .unwrap();
        let oidc_code = form_fields(&html).get("code").expect("code").clone();
        let (s, b) = start(
            &ctx,
            &name,
            &codes[1],
            json!({"type": "oidc", "oidc_code": oidc_code, "verifier": verifier}),
        )
        .await;
        assert_eq!(s, 201, "{b}");
    }

    async fn web_code(ctx: &Ctx, sub: &str) -> String {
        let answer = authorize(ctx, None).await;
        issue(ctx, fresh(sub));
        let html = callback_response(answer["url"].as_str().unwrap())
            .await
            .text()
            .await
            .unwrap();
        posted_code(&html)
    }

    #[sqlx::test]
    async fn an_identity_of_another_account_is_refused(pool: PgPool) {
        let ctx = setup(&pool).await;
        let (_, name, codes) = account(&ctx, "sub-own").await;
        // Someone else's identity: the code redeems, but not to this account.
        let other = create_user(&ctx.pool, true).await;
        link(&ctx, other, "sub-other").await;
        let oidc_code = web_code(&ctx, "sub-other").await;
        let (s, b) = start(
            &ctx,
            &name,
            &codes[0],
            json!({"type": "oidc", "oidc_code": oidc_code}),
        )
        .await;
        assert_eq!(
            (s, b["error"].as_str()),
            (401, Some("REQUEST_FACTOR_INVALID")),
            "{b}"
        );
        let open: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM account_requests WHERE state IN ('waiting', 'ready')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(open, 0, "nothing started");
    }

    #[sqlx::test]
    async fn a_code_redeems_once(pool: PgPool) {
        let ctx = setup(&pool).await;
        let (_, name, codes) = account(&ctx, "sub-once").await;
        let oidc_code = web_code(&ctx, "sub-once").await;
        let (s, b) = start(
            &ctx,
            &name,
            &codes[0],
            json!({"type": "oidc", "oidc_code": oidc_code}),
        )
        .await;
        assert_eq!(s, 201, "{b}");
        // Withdraw, then the same code again: spent.
        let secret = b["request_secret"].as_str().unwrap().to_string();
        let resp = client()
            .delete(format!("{}/auth/account-requests/current", ctx.server.url))
            .header("X-Kaiku-Request-Secret", &secret)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 204);
        let (s, b) = start(
            &ctx,
            &name,
            &codes[1],
            json!({"type": "oidc", "oidc_code": oidc_code}),
        )
        .await;
        assert_eq!(
            (s, b["error"].as_str()),
            (401, Some("REQUEST_FACTOR_INVALID")),
            "{b}"
        );
    }

    #[sqlx::test]
    async fn bootstrap_with_oidc_as_the_first_factor(pool: PgPool) {
        let ctx = setup(&pool).await;
        let (user, name, _) = account(&ctx, "sub-boot").await;
        let totp =
            super::super::helpers::login::enable_totp(&ctx.pool, &ctx.config, user, &name).await;
        sqlx::query("UPDATE users SET bootstrap_open = true WHERE id = $1")
            .bind(user)
            .execute(&ctx.pool)
            .await
            .unwrap();
        let oidc_code = web_code(&ctx, "sub-boot").await;
        let resp = client()
            .post(format!("{}/auth/account-requests", ctx.server.url))
            .header("x-kaiku-client", "android")
            .json(&json!({"username": name, "purpose": "bootstrap",
                          "first": {"type": "oidc", "oidc_code": oidc_code},
                          "totp_code": totp.generate_current().to_string()}))
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let b: Value = resp.json().await.unwrap_or(Value::Null);
        assert_eq!(status, 201, "{b}");
        assert!(
            b["request"]["factors"]
                .as_array()
                .unwrap()
                .contains(&json!("oidc")),
            "{b}"
        );
    }

    /// Open the bootstrap of `user`, who then has an authenticator app.
    async fn open_bootstrap(ctx: &Ctx, user: Uuid, name: &str) -> totp_rs::Totp {
        sqlx::query("UPDATE users SET bootstrap_open = true WHERE id = $1")
            .bind(user)
            .execute(&ctx.pool)
            .await
            .unwrap();
        super::super::helpers::login::enable_totp(&ctx.pool, &ctx.config, user, name).await
    }

    async fn start_bootstrap(
        ctx: &Ctx,
        name: &str,
        first: Value,
        totp: &totp_rs::Totp,
    ) -> (u16, Value) {
        let resp = client()
            .post(format!("{}/auth/account-requests", ctx.server.url))
            .header("x-kaiku-client", "android")
            .json(
                &json!({"username": name, "purpose": "bootstrap", "first": first,
                          "totp_code": totp.generate_current().to_string()}),
            )
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        (status, resp.json().await.unwrap_or(Value::Null))
    }

    async fn state_of(ctx: &Ctx, started: &Value) -> String {
        sqlx::query_scalar("SELECT state FROM account_requests WHERE id = $1::uuid")
            .bind(started["request"]["id"].as_str().expect("request id"))
            .fetch_one(&ctx.pool)
            .await
            .unwrap()
    }

    /// Unlinking a provider ends an open request that used one as a factor,
    /// as changing the password ends one that used the password. A request
    /// with other factors goes on, and so does another account's.
    #[sqlx::test]
    async fn unlinking_ends_requests_that_used_the_provider(pool: PgPool) {
        use super::super::oidc_handoff::unlink;
        let ctx = setup(&pool).await;
        let (user, name, codes) = account(&ctx, "sub-open").await;
        let oidc_code = web_code(&ctx, "sub-open").await;
        let second = json!({"type": "oidc", "oidc_code": oidc_code});
        let (s, with_provider) = start(&ctx, &name, &codes[0], second).await;
        assert_eq!(s, 201, "{with_provider}");
        let (other, other_name, other_codes) = account(&ctx, "sub-password").await;
        let second = json!({"type": "password", "password": PASSWORD});
        let (s, with_password) = start(&ctx, &other_name, &other_codes[0], second).await;
        assert_eq!(s, 201, "{with_password}");
        let (_, third_name, third_codes) = account(&ctx, "sub-third").await;
        let oidc_code = web_code(&ctx, "sub-third").await;
        let second = json!({"type": "oidc", "oidc_code": oidc_code});
        let (s, of_another) = start(&ctx, &third_name, &third_codes[0], second).await;
        assert_eq!(s, 201, "{of_another}");

        unlink(&ctx, user).await;
        unlink(&ctx, other).await;
        assert_eq!(state_of(&ctx, &with_provider).await, "void");
        assert_eq!(state_of(&ctx, &with_password).await, "waiting");
        assert_eq!(state_of(&ctx, &of_another).await, "waiting");
        let voided: Vec<Uuid> = sqlx::query_scalar(
            "SELECT subject_id FROM security_events WHERE event_type = 'request_void'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(voided, vec![user]);
    }

    /// A code from before the unlink starts no request after it, and neither
    /// does one whose provider changed or was switched off since.
    #[sqlx::test]
    async fn a_code_of_an_inactive_link_starts_nothing(pool: PgPool) {
        use super::super::oidc_handoff::unlink;
        let ctx = setup(&pool).await;
        let (user, name, codes) = account(&ctx, "sub-late").await;
        let totp = open_bootstrap(&ctx, user, &name).await;
        for (change, back) in [
            (
                "UPDATE oidc_providers SET issuer_url = 'https://moved.example'",
                format!("UPDATE oidc_providers SET issuer_url = '{}'", ctx.issuer),
            ),
            (
                "UPDATE oidc_providers SET enabled = false",
                "UPDATE oidc_providers SET enabled = true".to_string(),
            ),
            (
                "UPDATE server_config SET value = jsonb_set(value, '{oidc}', 'false')
                  WHERE key = 'auth_methods_allowed'",
                "UPDATE server_config SET value = jsonb_set(value, '{oidc}', 'true')
                  WHERE key = 'auth_methods_allowed'"
                    .to_string(),
            ),
        ] {
            let first = json!({"type": "oidc", "oidc_code": web_code(&ctx, "sub-late").await});
            let second = json!({"type": "oidc", "oidc_code": web_code(&ctx, "sub-late").await});
            sqlx::query(change).execute(&pool).await.unwrap();
            let (s, b) = start_bootstrap(&ctx, &name, first, &totp).await;
            assert_eq!(
                (s, b["error"].as_str()),
                (401, Some("INVALID_CREDENTIALS")),
                "{change}: {b}"
            );
            let (s, b) = start(&ctx, &name, &codes[0], second).await;
            assert_eq!(
                (s, b["error"].as_str()),
                (401, Some("REQUEST_FACTOR_INVALID")),
                "{change}: {b}"
            );
            // The start budget and the used code are not what this is about.
            for reset in [
                "DELETE FROM account_request_starts",
                "UPDATE recovery_codes SET used_at = NULL",
            ] {
                sqlx::query(reset).execute(&pool).await.unwrap();
            }
            sqlx::query(sqlx::AssertSqlSafe(back))
                .execute(&pool)
                .await
                .unwrap();
        }
        let for_bootstrap = web_code(&ctx, "sub-late").await;
        let for_recovery = web_code(&ctx, "sub-late").await;
        unlink(&ctx, user).await;
        let first = json!({"type": "oidc", "oidc_code": for_bootstrap});
        let (s, b) = start_bootstrap(&ctx, &name, first, &totp).await;
        assert_eq!(
            (s, b["error"].as_str()),
            (401, Some("INVALID_CREDENTIALS")),
            "{b}"
        );
        let second = json!({"type": "oidc", "oidc_code": for_recovery});
        let (s, b) = start(&ctx, &name, &codes[0], second).await;
        assert_eq!(
            (s, b["error"].as_str()),
            (401, Some("REQUEST_FACTOR_INVALID")),
            "{b}"
        );
        // Linked again, a new code starts the bootstrap (the refused tries
        // came from the links, not from the account).
        link(&ctx, user, "sub-late").await;
        let first = json!({"type": "oidc", "oidc_code": web_code(&ctx, "sub-late").await});
        let (s, b) = start_bootstrap(&ctx, &name, first, &totp).await;
        assert_eq!(s, 201, "{b}");
    }

    /// A code stands for the identity that signed in: once that is unlinked,
    /// another identity of the same provider does not make it good again.
    #[sqlx::test]
    async fn a_code_is_good_for_its_own_identity_only(pool: PgPool) {
        use super::super::oidc_handoff::unlink;
        let ctx = setup(&pool).await;
        let (user, name, codes) = account(&ctx, "sub-first").await;
        let totp = open_bootstrap(&ctx, user, &name).await;
        let for_bootstrap = web_code(&ctx, "sub-first").await;
        let for_recovery = web_code(&ctx, "sub-first").await;
        unlink(&ctx, user).await;
        link(&ctx, user, "sub-other").await;
        let first = json!({"type": "oidc", "oidc_code": for_bootstrap});
        let (s, b) = start_bootstrap(&ctx, &name, first, &totp).await;
        assert_eq!(
            (s, b["error"].as_str()),
            (401, Some("INVALID_CREDENTIALS")),
            "{b}"
        );
        let second = json!({"type": "oidc", "oidc_code": for_recovery});
        let (s, b) = start(&ctx, &name, &codes[0], second).await;
        assert_eq!(
            (s, b["error"].as_str()),
            (401, Some("REQUEST_FACTOR_INVALID")),
            "{b}"
        );
        let second = json!({"type": "oidc", "oidc_code": web_code(&ctx, "sub-other").await});
        let (s, b) = start(&ctx, &name, &codes[1], second).await;
        assert_eq!(s, 201, "{b}");
    }

    /// The switch and the provider cannot change between the check of a code
    /// and the request it starts.
    #[sqlx::test]
    async fn a_starting_request_holds_the_switch_and_the_provider(pool: PgPool) {
        use super::super::oidc_mock::switch_and_provider_wait_for;
        let ctx = setup(&pool).await;
        let (_, name, codes) = account(&ctx, "sub-hold").await;
        let second = json!({"type": "oidc", "oidc_code": web_code(&ctx, "sub-hold").await});
        let started = start(&ctx, &name, &codes[0], second);
        let (s, b) = switch_and_provider_wait_for(&pool, "account_requests", started).await;
        assert_eq!(s, 201, "{b}");
    }

    #[sqlx::test]
    async fn a_desktop_provider_error_reaches_the_app(pool: PgPool) {
        let ctx = setup(&pool).await;
        let answer = authorize(
            &ctx,
            Some(json!({"loopback_port": 50123,
                        "callback_path": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                        "client_challenge": "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"})),
        )
        .await;
        let state = query_of(answer["url"].as_str().unwrap())
            .get("state")
            .cloned()
            .unwrap();
        let resp = client()
            .get(format!("{}/auth/oidc/callback", ctx.server.url))
            .query(&[("state", state.as_str()), ("error", "access_denied")])
            .send()
            .await
            .unwrap();
        let html = resp.text().await.unwrap();
        let fields = form_fields(&html);
        assert_eq!(
            fields.get("flow_id").map(String::as_str),
            answer["flow_id"].as_str()
        );
        assert!(fields.contains_key("error"), "{html}");
    }

    async fn identity_of(ctx: &Ctx, user: Uuid) -> Uuid {
        sqlx::query_scalar("SELECT id FROM user_identities WHERE user_id = $1")
            .bind(user)
            .fetch_one(&ctx.pool)
            .await
            .unwrap()
    }

    #[sqlx::test]
    async fn a_code_whose_sign_in_aged_is_refused(pool: PgPool) {
        use fred::interfaces::KeysInterface;
        let ctx = setup(&pool).await;
        let (user, name, codes) = account(&ctx, "sub-aged").await;
        // A grant whose sign-in is now 301 s old (redeemed late).
        let grant = vc_server::auth::account_requests::recovery::RequestOidcGrant {
            user_id: Some(user),
            identity_id: Some(identity_of(&ctx, user).await),
            auth_time: Some(chrono::Utc::now() - chrono::Duration::seconds(301)),
            client_challenge: None,
        };
        let code = "aged-code-for-the-test-0000000000000000000";
        let redis = fred::clients::Client::new(
            fred::types::config::Config::from_url(&ctx.config.redis_url).unwrap(),
            None,
            None,
            None,
        );
        {
            use fred::interfaces::ClientLike;
            redis.connect();
            redis.wait_for_connect().await.unwrap();
        }
        let _: () = redis
            .set(
                vc_server::auth::account_requests::recovery::request_code_key(code),
                serde_json::to_string(&grant).unwrap(),
                Some(fred::types::Expiration::EX(60)),
                None,
                false,
            )
            .await
            .unwrap();
        let (s, b) = start(
            &ctx,
            &name,
            &codes[0],
            json!({"type": "oidc", "oidc_code": code}),
        )
        .await;
        assert_eq!(
            (s, b["error"].as_str()),
            (401, Some("REQUEST_FACTOR_INVALID")),
            "{b}"
        );
    }

    /// Codex r3: an OIDC first factor that turns stale while the start
    /// waits for the account lock is refused.
    #[sqlx::test]
    async fn bootstrap_oidc_freshness_is_rechecked_after_the_lock_wait(pool: PgPool) {
        use fred::interfaces::{ClientLike, KeysInterface};
        let ctx = setup(&pool).await;
        let (user, name, _) = account(&ctx, "sub-wait").await;
        let totp =
            super::super::helpers::login::enable_totp(&ctx.pool, &ctx.config, user, &name).await;
        sqlx::query("UPDATE users SET bootstrap_open = true WHERE id = $1")
            .bind(user)
            .execute(&ctx.pool)
            .await
            .unwrap();
        let grant = vc_server::auth::account_requests::recovery::RequestOidcGrant {
            user_id: Some(user),
            identity_id: Some(identity_of(&ctx, user).await),
            auth_time: Some(chrono::Utc::now() - chrono::Duration::seconds(298)),
            client_challenge: None,
        };
        let code = "wait-code-for-the-test-00000000000000000000";
        let redis = fred::clients::Client::new(
            fred::types::config::Config::from_url(&ctx.config.redis_url).unwrap(),
            None,
            None,
            None,
        );
        redis.connect();
        redis.wait_for_connect().await.unwrap();
        let _: () = redis
            .set(
                vc_server::auth::account_requests::recovery::request_code_key(code),
                serde_json::to_string(&grant).unwrap(),
                Some(fred::types::Expiration::EX(60)),
                None,
                false,
            )
            .await
            .unwrap();
        let mut hold = pool.begin().await.unwrap();
        vc_server::approvals::transition::lock_accounts(&mut hold, &[user])
            .await
            .unwrap();
        let start = async {
            client()
                .post(format!("{}/auth/account-requests", ctx.server.url))
                .header("x-kaiku-client", "android")
                .json(&json!({"username": name, "purpose": "bootstrap",
                              "first": {"type": "oidc", "oidc_code": code},
                              "totp_code": totp.generate_current().to_string()}))
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        };
        let release = async {
            super::super::helpers::wait_for_lock_waiters(&pool, 1).await;
            tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            hold.commit().await.unwrap();
        };
        let (status, ()) = tokio::join!(start, release);
        assert_eq!(status, 401, "stale after the wait");
    }
}
