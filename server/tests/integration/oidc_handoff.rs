//! OIDC sign-in hand-offs (C27 OIDC variant, C29 step 8): the desktop gets
//! the hand-off page (a form POST of a one-time code to its loopback), the
//! Android app `kaiku://auth/callback?code=…`, the browser a `LoginStep` by
//! `postMessage` with the attempt cookie; the code plus the verifier yields
//! a `LoginStep` at `POST /auth/oidc/desktop/exchange`. Never a session.
//!
//! Uses the mock provider of `oidc_mock` and follows the real redirects.
//!
//! Run tests: `cargo test --test integration oidc_handoff`

use std::collections::HashMap;

use fred::interfaces::KeysInterface;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use uuid::Uuid;
use vc_server::auth::mfa_crypto::{decrypt_mfa_secret, encrypt_mfa_secret};
use vc_server::auth::oidc::{handoff_key, OidcFlowState};

use super::oidc_mock::{
    another_issuer, callback_response, change_issuer, change_provider, client, create_user, follow,
    form_fields, fresh, issue, link, query_of, setup, setup_with, switch_and_provider_wait_for,
    Ctx, DESKTOP_RETURN,
};

/// RFC 7636 appendix B verifier and its S256 challenge.
const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";
/// The desktop listener's port and per-flow path.
const PORT: &str = "50123";
const CALLBACK_PATH: &str = "cGF0aHBhdGhwYXRocGF0aHBhdGhwYXRocGF0aHBhdGg";

/// Start a desktop sign-in (C29 step 8); returns `(status, body)`.
async fn start_desktop_login(ctx: &Ctx, challenge: Option<&str>) -> (u16, Value) {
    let mut query = vec![("loopback_port", PORT), ("callback_path", CALLBACK_PATH)];
    if let Some(challenge) = challenge {
        query.push(("client_challenge", challenge));
    }
    let resp = client()
        .get(format!(
            "{}/auth/oidc/authorize/{}",
            ctx.server.url, ctx.slug
        ))
        .query(&query)
        .header("x-kaiku-client", "desktop")
        .send()
        .await
        .expect("authorize");
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

/// The provider URL and the flow id of a desktop start.
async fn provider_url(ctx: &Ctx) -> (String, String) {
    let (status, body) = start_desktop_login(ctx, Some(CHALLENGE)).await;
    assert_eq!(status, 200, "start desktop login: {body}");
    (
        body["url"].as_str().expect("url").to_string(),
        body["flow_id"].as_str().expect("flow_id").to_string(),
    )
}

/// The hand-off page's fields after the provider round trip.
async fn handoff(ctx: &Ctx, sub: &str) -> (String, HashMap<String, String>) {
    let (url, flow_id) = provider_url(ctx).await;
    issue(ctx, fresh(sub));
    let resp = callback_response(&url).await;
    assert_eq!(resp.status().as_u16(), 200);
    let html = resp.text().await.unwrap();
    (flow_id, form_fields(&html))
}

async fn exchange(ctx: &Ctx, code: &str, verifier: &str) -> (u16, Value) {
    let resp = client()
        .post(format!("{}/auth/oidc/desktop/exchange", ctx.server.url))
        .json(&json!({ "code": code, "verifier": verifier }))
        .send()
        .await
        .expect("exchange");
    let status = resp.status().as_u16();
    (status, resp.json().await.unwrap_or(Value::Null))
}

/// A password user with the identity `sub` linked and TOTP on (so the OIDC
/// first factor leads to `totp_required`).
async fn linked_user(ctx: &Ctx, sub: &str) -> Uuid {
    let user = create_user(&ctx.pool, true).await;
    link(ctx, user, sub).await;
    let name: String = sqlx::query_scalar("SELECT username FROM users WHERE id = $1")
        .bind(user)
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
    super::helpers::login::enable_totp(&ctx.pool, &ctx.config, user, &name).await;
    user
}

async fn redis(ctx: &Ctx) -> fred::clients::Client {
    vc_server::db::create_redis_client(&ctx.config.redis_url)
        .await
        .expect("redis")
}

/// C29 step 8: the callback answers the desktop with the hand-off page (a
/// form POST to its loopback), never a redirect with the code.
#[sqlx::test]
async fn oidc_desktop_gets_the_handoff_page(pool: PgPool) {
    let ctx = setup(&pool).await;
    linked_user(&ctx, "sub-desktop").await;
    let (url, flow_id) = provider_url(&ctx).await;
    issue(&ctx, fresh("sub-desktop"));
    let resp = callback_response(&url).await;
    assert_eq!(resp.status().as_u16(), 200);
    let h = resp.headers().clone();
    assert!(h.get("location").is_none());
    assert_eq!(h["cache-control"], "no-store");
    assert_eq!(h["referrer-policy"], "no-referrer");
    let csp = h["content-security-policy"].to_str().unwrap().to_string();
    assert!(
        csp.contains(&format!(
            "form-action http://127.0.0.1:{PORT}/callback/{CALLBACK_PATH}"
        )),
        "{csp}"
    );
    let html = resp.text().await.unwrap();
    let fields = form_fields(&html);
    assert_eq!(fields["flow_id"], flow_id);
    let code = &fields["code"];
    assert!(code.len() >= 43, "code has at least 256 bits");
    let ttl: i64 = redis(&ctx).await.ttl(handoff_key(code)).await.expect("ttl");
    assert!((1..=60).contains(&ttl), "ttl {ttl}");
}

/// The code plus the verifier yields a `LoginStep` (never a session),
/// exactly once; the attempt is bound to the same verifier.
#[sqlx::test]
async fn oidc_exchange_returns_a_login_step(pool: PgPool) {
    let ctx = setup(&pool).await;
    let user = linked_user(&ctx, "sub-step").await;
    let (_, fields) = handoff(&ctx, "sub-step").await;
    let (status, step) = exchange(&ctx, &fields["code"], VERIFIER).await;
    assert_eq!(status, 202, "{step}");
    assert_eq!(step["status"], "totp_required");
    assert_eq!(step["attempt"]["kind"], "oidc");
    assert!(step.get("access_token").is_none());
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE user_id = $1")
        .bind(user)
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
    assert_eq!(sessions, 0);
    let id = step["attempt"]["attempt_id"].as_str().unwrap();
    let resp = client()
        .post(format!("{}/auth/login-attempts/{id}/poll", ctx.server.url))
        .header("x-kaiku-client", "desktop")
        .json(&json!({ "verifier": VERIFIER }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    let (status, body) = exchange(&ctx, &fields["code"], VERIFIER).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "OIDC_HANDOFF_INVALID");
}

/// A provider error reaches the desktop on the hand-off page as `error`.
#[sqlx::test]
async fn test_desktop_error_hand_back_is_the_handoff_page(pool: PgPool) {
    let ctx = setup(&pool).await;
    let (url, flow_id) = provider_url(&ctx).await;
    let state = query_of(&url)["state"].clone();
    let resp = client()
        .get(format!(
            "{}/auth/oidc/callback?error=access_denied&state={state}",
            ctx.server.url
        ))
        .send()
        .await
        .expect("callback");
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.headers()["cache-control"], "no-store");
    let fields = form_fields(&resp.text().await.unwrap());
    assert_eq!(fields["flow_id"], flow_id);
    assert_eq!(fields["error"], "OIDC_PROVIDER_ERROR");
    assert!(!fields.contains_key("code"));
}

/// The attempt records the native app's address and user agent.
#[sqlx::test]
async fn test_exchange_records_ip_and_user_agent(pool: PgPool) {
    let ctx = setup(&pool).await;
    let user = linked_user(&ctx, "sub-ua").await;
    let (_, fields) = handoff(&ctx, "sub-ua").await;
    let resp = client()
        .post(format!("{}/auth/oidc/desktop/exchange", ctx.server.url))
        .header("user-agent", "Kaiku-Desktop-Test/1.0")
        .json(&json!({ "code": fields["code"], "verifier": VERIFIER }))
        .send()
        .await
        .expect("exchange");
    assert_eq!(resp.status().as_u16(), 202);
    let (ip, ua, class): (Option<String>, Option<String>, String) = sqlx::query_as(
        "SELECT host(ip), user_agent, client_class FROM login_attempts WHERE user_id = $1",
    )
    .bind(user)
    .fetch_one(&ctx.pool)
    .await
    .expect("attempt");
    assert_eq!(ip.as_deref(), Some("127.0.0.1"));
    assert_eq!(ua.as_deref(), Some("Kaiku-Desktop-Test/1.0"));
    assert_eq!(class, "desktop");
}

/// Without the verifier the code is worthless, and a wrong guess burns it.
#[sqlx::test]
async fn test_desktop_code_needs_the_matching_verifier(pool: PgPool) {
    let ctx = setup(&pool).await;
    linked_user(&ctx, "sub-verifier").await;
    let (_, fields) = handoff(&ctx, "sub-verifier").await;
    let code = &fields["code"];
    let (status, body) = exchange(&ctx, code, &"A".repeat(43)).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "OIDC_HANDOFF_INVALID");
    let (status, _) = exchange(&ctx, code, CHALLENGE).await;
    assert_eq!(status, 400);
    let (status, body) = exchange(&ctx, code, VERIFIER).await;
    assert_eq!(status, 400, "code was consumed by the failed attempt");
    assert_eq!(body["error"], "OIDC_HANDOFF_INVALID");
}

/// An account without a second step gets the neutral answer on the
/// hand-off page (no code).
#[sqlx::test]
async fn test_no_second_step_is_neutral(pool: PgPool) {
    let ctx = setup(&pool).await;
    let user = create_user(&ctx.pool, true).await;
    link(&ctx, user, "sub-neutral").await;
    let (_, fields) = handoff(&ctx, "sub-neutral").await;
    assert_eq!(
        fields.get("error").map(String::as_str),
        Some("INVALID_CREDENTIALS")
    );
    assert!(!fields.contains_key("code"));
}

/// An identity linked to no account: the desktop gets the reason on the
/// hand-off page, Android in its callback, and nobody gets a code.
#[sqlx::test]
async fn test_unknown_identity_is_told_apart_from_a_failed_sign_in(pool: PgPool) {
    let ctx = setup(&pool).await;
    let (_, fields) = handoff(&ctx, "sub-nobody").await;
    assert_eq!(
        fields.get("error").map(String::as_str),
        Some("OIDC_ACCOUNT_NOT_FOUND")
    );
    assert!(!fields.contains_key("code"));

    let resp = client()
        .get(format!(
            "{}/auth/oidc/authorize/{}",
            ctx.server.url, ctx.slug
        ))
        .query(&[("client_challenge", CHALLENGE)])
        .header("x-kaiku-client", "android")
        .send()
        .await
        .expect("authorize");
    let body: Value = resp.json().await.unwrap();
    let resp = callback_response(body["url"].as_str().unwrap()).await;
    let location = resp.headers()["location"].to_str().unwrap().to_string();
    assert_eq!(
        location,
        "kaiku://auth/callback?error=OIDC_ACCOUNT_NOT_FOUND"
    );
}

#[sqlx::test]
async fn test_unknown_code_is_refused(pool: PgPool) {
    let ctx = setup(&pool).await;
    let (status, body) = exchange(&ctx, "never-issued", VERIFIER).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "OIDC_HANDOFF_INVALID");
}

/// An older desktop app (no `client_challenge`, or the pre-v1.0
/// `redirect_uri`) is refused at the start.
#[sqlx::test]
async fn test_desktop_login_without_challenge_is_outdated(pool: PgPool) {
    let ctx = setup(&pool).await;
    let (status, body) = start_desktop_login(&ctx, None).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"], "OIDC_CLIENT_OUTDATED");
    let resp = client()
        .get(format!(
            "{}/auth/oidc/authorize/{}",
            ctx.server.url, ctx.slug
        ))
        .query(&[
            ("redirect_uri", DESKTOP_RETURN),
            ("client_challenge", CHALLENGE),
        ])
        .header("x-kaiku-client", "desktop")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 400);
    let body: Value = resp.json().await.unwrap();
    assert_eq!(body["error"], "OIDC_CLIENT_OUTDATED");
}

/// A pre-v1.0 desktop flow state (a loopback `redirect_uri`) hands back an
/// error code, never a code or tokens.
#[sqlx::test]
async fn test_legacy_desktop_state_hands_back_outdated(pool: PgPool) {
    let ctx = setup(&pool).await;
    linked_user(&ctx, "sub-legacy").await;
    let (url, _) = provider_url(&ctx).await;
    let key = format!(
        "oidc:state:{}",
        hex::encode(Sha256::digest(query_of(&url)["state"].as_bytes()))
    );
    let enc_key = hex::decode(ctx.config.mfa_encryption_key.as_ref().expect("key")).expect("hex");
    let redis = redis(&ctx).await;
    let stored: String = redis.get(&key).await.expect("stored state");
    let mut flow: OidcFlowState =
        serde_json::from_str(&decrypt_mfa_secret(&stored, &enc_key).expect("decrypt")).unwrap();
    flow.native = None;
    flow.client_redirect_uri = Some(DESKTOP_RETURN.to_string());
    let enc = encrypt_mfa_secret(&serde_json::to_string(&flow).unwrap(), &enc_key).unwrap();
    redis
        .set::<(), _, _>(&key, enc.as_str(), None, None, false)
        .await
        .unwrap();
    issue(&ctx, fresh("sub-legacy"));
    let chain = follow(&url).await;
    assert_eq!(
        chain.result.get("error").map(String::as_str),
        Some("OIDC_CLIENT_OUTDATED"),
        "{:?}",
        chain.result
    );
    assert!(!chain.result.contains_key("code"));
}

/// The browser popup gets a `LoginStep` by `postMessage` and the attempt
/// cookie, never tokens.
#[sqlx::test]
async fn oidc_callback_returns_a_login_step(pool: PgPool) {
    let ctx = setup(&pool).await;
    linked_user(&ctx, "sub-browser").await;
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
    issue(&ctx, fresh("sub-browser"));
    let resp = callback_response(&url).await;
    assert_eq!(resp.status().as_u16(), 200);
    let cookies: Vec<String> = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|v| v.to_str().unwrap().to_string())
        .collect();
    assert!(
        cookies.iter().any(|c| c.contains("kaiku_attempt=")),
        "{cookies:?}"
    );
    assert!(
        !cookies.iter().any(|c| c.contains("kaiku_refresh=")),
        "{cookies:?}"
    );
    let html = resp.text().await.unwrap();
    assert!(html.contains("\"type\":\"oidc-callback\""), "{html}");
    assert!(html.contains("\"status\":\"totp_required\""), "{html}");
    assert!(html.contains("\"attempt\""), "{html}");
    assert!(!html.contains("access_token"), "{html}");
}

/// Android's Custom Tab gets only `kaiku://auth/callback?code=…`.
#[sqlx::test]
async fn android_oidc_gets_code_only(pool: PgPool) {
    let ctx = setup(&pool).await;
    linked_user(&ctx, "sub-android").await;
    let resp = client()
        .get(format!(
            "{}/auth/oidc/authorize/{}",
            ctx.server.url, ctx.slug
        ))
        .query(&[("client_challenge", CHALLENGE)])
        .header("x-kaiku-client", "android")
        .send()
        .await
        .expect("authorize");
    assert_eq!(resp.status().as_u16(), 200);
    let body: Value = resp.json().await.unwrap();
    issue(&ctx, fresh("sub-android"));
    let resp = callback_response(body["url"].as_str().unwrap()).await;
    assert!(resp.status().is_redirection());
    let location = resp.headers()["location"].to_str().unwrap().to_string();
    assert!(
        location.starts_with("kaiku://auth/callback?code="),
        "{location}"
    );
    let q = query_of(&location);
    assert_eq!(q.keys().collect::<Vec<_>>(), vec!["code"]);
    let resp = client()
        .post(format!("{}/auth/oidc/desktop/exchange", ctx.server.url))
        .header("x-kaiku-client", "android")
        .json(&json!({ "code": q["code"], "verifier": VERIFIER }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 202);
}

/// A provider found by discovery proves the identity with its ID token: no
/// ID token, one for another flow or key, or a user info that names someone
/// else fails the exchange, for a sign-in and for a link.
#[sqlx::test]
async fn the_identity_comes_from_the_verified_id_token(pool: PgPool) {
    use super::oidc_mock::NextToken;
    let ctx = setup(&pool).await;
    let user = linked_user(&ctx, "sub-proven").await;
    linked_user(&ctx, "sub-named").await;
    let (sid, token) =
        super::helpers::create_session_with_token(&ctx.pool, &ctx.config, user).await;
    let proven = || fresh("sub-proven");
    for (what, next) in [
        (
            "no ID token",
            NextToken {
                no_id_token: true,
                ..proven()
            },
        ),
        (
            "another subject",
            NextToken {
                userinfo_sub: Some("sub-named".to_string()),
                ..proven()
            },
        ),
        (
            "another nonce",
            NextToken {
                nonce_override: Some("other".to_string()),
                ..proven()
            },
        ),
        (
            "another key",
            NextToken {
                sign_with_other_key: true,
                ..proven()
            },
        ),
    ] {
        let (url, _) = provider_url(&ctx).await;
        issue(&ctx, next.clone());
        let html = callback_response(&url).await.text().await.unwrap();
        let fields = form_fields(&html);
        assert_eq!(
            fields.get("error").map(String::as_str),
            Some("OIDC_EXCHANGE_FAILED"),
            "{what}"
        );
        assert!(!fields.contains_key("code"), "{what}");

        super::helpers::grant_step_up(&ctx.pool, sid, "identity.link", "").await;
        let resp = client()
            .get(format!(
                "{}/auth/me/identities/authorize/{}?response=json",
                ctx.server.url, ctx.slug
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        let body: Value = resp.json().await.unwrap();
        let html = callback_response(body["url"].as_str().unwrap())
            .await
            .text()
            .await
            .unwrap();
        assert!(
            html.contains("\"error_code\":\"OIDC_EXCHANGE_FAILED\""),
            "{what}: {html}"
        );
    }
    let (_, fields) = handoff(&ctx, "sub-proven").await;
    assert!(fields.contains_key("code"), "the unchanged answer signs in");
}

/// A provider with an issuer address is asked for the user info only where
/// its discovery says, whatever address is entered next to it.
#[sqlx::test]
async fn an_entered_user_info_address_is_not_used_with_an_issuer(pool: PgPool) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let ctx = setup(&pool).await;
    linked_user(&ctx, "sub-info").await;
    let asked = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = asked.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other = format!("http://{}/userinfo", listener.local_addr().unwrap());
    let router = axum::Router::new().fallback(move || async move {
        counter.fetch_add(1, Ordering::SeqCst);
        axum::Json(json!({ "sub": "sub-info" }))
    });
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    for entered in [other.as_str(), ""] {
        change_provider(
            &ctx,
            json!({ "issuer_url": ctx.issuer, "userinfo_url": entered }),
        )
        .await;
        let (_, fields) = handoff(&ctx, "sub-info").await;
        assert!(fields.contains_key("code"), "{entered:?}: {fields:?}");
    }
    assert_eq!(asked.load(Ordering::SeqCst), 0);
}

/// Whether each of `user`'s listed links is said to sign in.
async fn active_links(ctx: &Ctx, user: Uuid) -> Vec<bool> {
    let (_, token) = super::helpers::create_session_with_token(&ctx.pool, &ctx.config, user).await;
    let list: Value = client()
        .get(format!("{}/auth/me/identities", ctx.server.url))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    list["identities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["active"].as_bool().expect("active"))
        .collect()
}

/// A link belongs to the issuer that proved it: once the provider's issuer
/// is changed it signs nobody in, also not someone with the same subject
/// there, who can link their own; changed back, it signs in again.
#[sqlx::test]
async fn a_link_belongs_to_its_issuer(pool: PgPool) {
    let ctx = setup(&pool).await;
    let user = linked_user(&ctx, "sub-same").await;
    let (_, fields) = handoff(&ctx, "sub-same").await;
    assert!(fields.contains_key("code"), "{fields:?}");

    change_issuer(&ctx, &another_issuer(&ctx).await).await;
    let (_, fields) = handoff(&ctx, "sub-same").await;
    assert_eq!(
        fields.get("error").map(String::as_str),
        Some("OIDC_ACCOUNT_NOT_FOUND")
    );
    // Still listed for its owner, who can unlink it, as no longer valid.
    assert_eq!(active_links(&ctx, user).await, vec![false]);
    // The person with that subject at the new issuer is someone else.
    let other = create_user(&ctx.pool, true).await;
    let current: String =
        sqlx::query_scalar("SELECT issuer_url FROM oidc_providers WHERE slug = $1")
            .bind(&ctx.slug)
            .fetch_one(&ctx.pool)
            .await
            .unwrap();
    vc_server::db::insert_user_identity(&ctx.pool, other, &ctx.slug, &current, "sub-same", None)
        .await
        .expect("the same subject at another issuer");

    change_issuer(&ctx, &ctx.issuer).await;
    assert_eq!(active_links(&ctx, user).await, vec![true]);
    let (_, fields) = handoff(&ctx, "sub-same").await;
    let (status, step) = exchange(&ctx, &fields["code"], VERIFIER).await;
    assert_eq!(status, 202, "{step}");
    let owner: Uuid = sqlx::query_scalar("SELECT user_id FROM login_attempts WHERE id = $1::uuid")
        .bind(step["attempt"]["attempt_id"].as_str().unwrap())
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
    assert_eq!(owner, user);
}

/// A link without an issuer (its provider was gone when issuers were first
/// recorded) signs nobody in and stays as it is; its owner can unlink it.
#[sqlx::test]
async fn a_link_without_an_issuer_never_signs_in(pool: PgPool) {
    let ctx = setup(&pool).await;
    let user = linked_user(&ctx, "sub-old").await;
    sqlx::query("UPDATE user_identities SET issuer = NULL")
        .execute(&pool)
        .await
        .unwrap();
    for _ in 0..2 {
        let (_, fields) = handoff(&ctx, "sub-old").await;
        assert_eq!(
            fields.get("error").map(String::as_str),
            Some("OIDC_ACCOUNT_NOT_FOUND")
        );
    }
    let issuer: Option<String> =
        sqlx::query_scalar("SELECT issuer FROM user_identities WHERE user_id = $1")
            .bind(user)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(issuer, None);
    assert_eq!(active_links(&ctx, user).await, vec![false]);
    unlink(&ctx, user).await;
    link(&ctx, user, "sub-old").await;
    let (_, fields) = handoff(&ctx, "sub-old").await;
    assert!(fields.contains_key("code"), "linked again: {fields:?}");
}

/// A provider with an issuer address is used only through its discovery:
/// while that fails, its manual addresses sign nobody in and link nothing,
/// neither for a flow already on its way nor for a new one.
#[sqlx::test]
async fn an_issuer_without_discovery_is_not_available(pool: PgPool) {
    let ctx = setup(&pool).await;
    let user = linked_user(&ctx, "sub-down").await;
    let (sid, token) =
        super::helpers::create_session_with_token(&ctx.pool, &ctx.config, user).await;
    let start_link = || async {
        super::helpers::grant_step_up(&ctx.pool, sid, "identity.link", "").await;
        let resp = client()
            .get(format!(
                "{}/auth/me/identities/authorize/{}?response=json",
                ctx.server.url, ctx.slug
            ))
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        (status, resp.json::<Value>().await.unwrap())
    };
    let (sign_in, _) = provider_url(&ctx).await;
    let (_, linking) = start_link().await;
    issue(&ctx, fresh("sub-down"));

    // Nothing listens at the issuer; the manual addresses work.
    let issuer = &ctx.issuer;
    change_provider(
        &ctx,
        json!({
            "issuer_url": "http://127.0.0.1:9",
            "authorization_url": format!("{issuer}/authorize"),
            "token_url": format!("{issuer}/token"),
            "userinfo_url": format!("{issuer}/userinfo"),
        }),
    )
    .await;
    // Even a link that names the configured issuer.
    sqlx::query("UPDATE user_identities SET issuer = 'http://127.0.0.1:9'")
        .execute(&pool)
        .await
        .unwrap();

    let html = callback_response(&sign_in).await.text().await.unwrap();
    let fields = form_fields(&html);
    assert_eq!(
        fields.get("error").map(String::as_str),
        Some("OIDC_EXCHANGE_FAILED")
    );
    assert!(!fields.contains_key("code"));
    let html = callback_response(linking["url"].as_str().unwrap())
        .await
        .text()
        .await
        .unwrap();
    assert!(
        html.contains("\"error_code\":\"OIDC_EXCHANGE_FAILED\""),
        "{html}"
    );
    let (status, body) = start_desktop_login(&ctx, Some(CHALLENGE)).await;
    assert_eq!(
        (status, body["error"].as_str()),
        (404, Some("OIDC_PROVIDER_NOT_FOUND")),
        "{body}"
    );
    let (status, body) = start_link().await;
    assert_eq!(
        (status, body["error"].as_str()),
        (404, Some("OIDC_PROVIDER_NOT_FOUND")),
        "{body}"
    );

    // Reachable again and loaded again: it works.
    change_issuer(&ctx, issuer).await;
    sqlx::query("UPDATE user_identities SET issuer = $1")
        .bind(issuer)
        .execute(&pool)
        .await
        .unwrap();
    let (_, fields) = handoff(&ctx, "sub-down").await;
    assert!(fields.contains_key("code"), "{fields:?}");
}

/// A provider whose discovery failed when it was loaded becomes available
/// without another load: a start tries it again after a pause, and so does
/// listing the providers, which is what the sign-in page asks for.
#[sqlx::test]
async fn a_missing_provider_comes_back_by_itself(pool: PgPool) {
    use std::sync::atomic::Ordering;
    use std::time::Duration;
    let pause = Duration::from_secs(3);
    let ctx = setup_with(&pool, false, Some(pause)).await;
    let user = linked_user(&ctx, "sub-back").await;
    let asked = || ctx.discovery.asked.load(Ordering::SeqCst);
    let load_while_down = || async {
        ctx.discovery.down.store(true, Ordering::SeqCst);
        change_issuer(&ctx, &ctx.issuer).await;
        ctx.discovery.down.store(false, Ordering::SeqCst);
    };

    load_while_down().await;
    let before = asked();
    for _ in 0..2 {
        let (status, body) = start_desktop_login(&ctx, Some(CHALLENGE)).await;
        assert_eq!(status, 404, "{body}");
    }
    assert_eq!(asked(), before, "not tried again within the pause");
    tokio::time::sleep(pause).await;
    let (_, fields) = handoff(&ctx, "sub-back").await;
    assert!(fields.contains_key("code"), "{fields:?}");
    assert_eq!(asked(), before + 1);

    load_while_down().await;
    let before = asked();
    let listed = || async {
        let list: Value = client()
            .get(format!("{}/auth/oidc/providers", ctx.server.url))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        list["providers"].as_array().unwrap().len()
    };
    assert_eq!(listed().await, 0);
    tokio::time::sleep(pause).await;
    let mut found = 0;
    for _ in 0..100 {
        found = listed().await;
        if found > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(found, 1);
    assert_eq!(asked(), before + 1);
    assert_eq!(active_links(&ctx, user).await, vec![true]);
}

/// The switch and the provider are read after the wait for the account lock,
/// from the database: what changed meanwhile keeps the sign-in from starting.
#[sqlx::test]
async fn a_sign_in_is_decided_after_the_lock_wait(pool: PgPool) {
    let ctx = setup(&pool).await;
    let user = linked_user(&ctx, "sub-wait").await;
    for (change, back, want) in [
        (
            "UPDATE server_config SET value = jsonb_set(value, '{oidc}', 'false')
              WHERE key = 'auth_methods_allowed'"
                .to_string(),
            "UPDATE server_config SET value = jsonb_set(value, '{oidc}', 'true')
              WHERE key = 'auth_methods_allowed'"
                .to_string(),
            (403, "AUTH_METHOD_DISABLED"),
        ),
        (
            "UPDATE oidc_providers SET enabled = false".to_string(),
            "UPDATE oidc_providers SET enabled = true".to_string(),
            (400, "OIDC_HANDOFF_INVALID"),
        ),
        (
            "UPDATE oidc_providers SET issuer_url = 'https://moved.example'".to_string(),
            format!("UPDATE oidc_providers SET issuer_url = '{}'", ctx.issuer),
            (400, "OIDC_HANDOFF_INVALID"),
        ),
        (
            format!(
                "INSERT INTO global_bans (user_id, banned_by, reason)
                 VALUES ('{user}', '{user}', 'test')"
            ),
            "DELETE FROM global_bans".to_string(),
            (403, "ACCOUNT_BANNED"),
        ),
    ] {
        let (_, fields) = handoff(&ctx, "sub-wait").await;
        let mut holder = pool.begin().await.unwrap();
        vc_server::approvals::transition::lock_accounts(&mut holder, &[user])
            .await
            .unwrap();
        let ((status, body), ()) = tokio::join!(exchange(&ctx, &fields["code"], VERIFIER), async {
            super::helpers::wait_for_lock_waiters(&pool, 1).await;
            sqlx::query(sqlx::AssertSqlSafe(change.clone()))
                .execute(&pool)
                .await
                .unwrap();
            holder.commit().await.unwrap();
        });
        assert_eq!(
            (status, body["error"].as_str()),
            (want.0, Some(want.1)),
            "{change}"
        );
        sqlx::query(sqlx::AssertSqlSafe(back))
            .execute(&pool)
            .await
            .unwrap();
    }
    let attempts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM login_attempts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(attempts, 0);
    // The link counts as used only once a sign-in started.
    let used = || async {
        sqlx::query_scalar::<_, bool>(
            "SELECT last_used_at IS NOT NULL FROM user_identities WHERE user_id = $1",
        )
        .bind(user)
        .fetch_one(&pool)
        .await
        .unwrap()
    };
    let (_, fields) = handoff(&ctx, "sub-wait").await;
    assert!(!used().await);
    let (status, step) = exchange(&ctx, &fields["code"], VERIFIER).await;
    assert_eq!(status, 202, "{step}");
    assert!(used().await);
}

/// The switch and the provider cannot change between the decision on a
/// sign-in and its attempt.
#[sqlx::test]
async fn a_starting_sign_in_holds_the_switch_and_the_provider(pool: PgPool) {
    let ctx = setup(&pool).await;
    linked_user(&ctx, "sub-hold").await;
    let (_, fields) = handoff(&ctx, "sub-hold").await;
    let (status, step) = switch_and_provider_wait_for(
        &pool,
        "login_attempts",
        exchange(&ctx, &fields["code"], VERIFIER),
    )
    .await;
    assert_eq!(status, 202, "{step}");
}

/// Unlink `user`'s only identity through the API from a fresh full session.
pub(super) async fn unlink(ctx: &Ctx, user: Uuid) -> Uuid {
    let (sid, token) =
        super::helpers::create_session_with_token(&ctx.pool, &ctx.config, user).await;
    let id: Uuid = sqlx::query_scalar("SELECT id FROM user_identities WHERE user_id = $1")
        .bind(user)
        .fetch_one(&ctx.pool)
        .await
        .unwrap();
    super::helpers::grant_step_up(&ctx.pool, sid, "identity.unlink", &id.to_string()).await;
    let resp = client()
        .delete(format!("{}/auth/me/identities/{id}", ctx.server.url))
        .bearer_auth(&token)
        .send()
        .await
        .expect("unlink");
    assert_eq!(resp.status().as_u16(), 204);
    sid
}

/// Unlinking a provider ends the sessions that signed in through it and the
/// open provider sign-ins of the account; everything else goes on. The
/// event names how many sessions ended.
#[sqlx::test]
async fn unlinking_ends_what_signed_in_through_the_provider(pool: PgPool) {
    let ctx = setup(&pool).await;
    let user = linked_user(&ctx, "sub-unlink").await;
    let bystander = linked_user(&ctx, "sub-bystander").await;
    let session = |owner: Uuid, methods: &'static [&'static str]| {
        let pool = pool.clone();
        async move {
            let sid = Uuid::now_v7();
            super::helpers::insert_session_row(&pool, sid, owner, false).await;
            sqlx::query("UPDATE sessions SET auth_methods = $2 WHERE id = $1")
                .bind(sid)
                .bind(methods)
                .execute(&pool)
                .await
                .unwrap();
            sid
        }
    };
    let by_phone = session(user, &["oidc", "phone_confirm"]).await;
    let by_totp = session(user, &["oidc", "totp"]).await;
    let by_password = session(user, &["password", "totp"]).await;
    let foreign = session(bystander, &["oidc", "totp"]).await;
    let (_, fields) = handoff(&ctx, "sub-unlink").await;
    let (status, step) = exchange(&ctx, &fields["code"], VERIFIER).await;
    assert_eq!(status, 202, "{step}");
    let attempt = step["attempt"]["attempt_id"].as_str().unwrap().to_string();
    // A code that was handed out before the unlink.
    let (_, waiting) = handoff(&ctx, "sub-unlink").await;

    let acting = unlink(&ctx, user).await;

    let reason = |sid: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>("SELECT end_reason FROM sessions WHERE id = $1")
                .bind(sid)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(reason(by_phone).await.as_deref(), Some("factor_ended"));
    assert_eq!(reason(by_totp).await.as_deref(), Some("factor_ended"));
    for goes_on in [by_password, foreign, acting] {
        assert_eq!(reason(goes_on).await, None);
    }
    let state: String = sqlx::query_scalar("SELECT state FROM login_attempts WHERE id = $1::uuid")
        .bind(&attempt)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(state, "expired");
    let details: Value = sqlx::query_scalar(
        "SELECT details FROM security_events
          WHERE subject_id = $1 AND event_type = 'step_up_action'",
    )
    .bind(user)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(details["action"], "identity.unlink");
    assert_eq!(details["ended_sessions"], 2);

    let (status, body) = exchange(&ctx, &waiting["code"], VERIFIER).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(body["error"], "OIDC_HANDOFF_INVALID");
}

/// The exchange is rate limited like the other OIDC routes.
#[sqlx::test]
async fn test_exchange_is_rate_limited(pool: PgPool) {
    let ctx = setup_with(&pool, true, None).await;
    let mut limited = false;
    // AuthOther allows 40 requests per minute and IP.
    for _ in 0..60 {
        let (status, _) = exchange(&ctx, "never-issued", VERIFIER).await;
        if status == 429 {
            limited = true;
            break;
        }
        assert_eq!(status, 400);
    }
    assert!(limited, "exchange must be rate limited");
}
