//! Linking a sign-in provider: the callback only proves the identity and
//! hands back a one-time code; the session that started the link redeems it
//! at `POST /auth/me/identities/link`, which links the identity.
//!
//! Uses the mock provider of `oidc_mock` and follows the real redirects.
//!
//! Run tests: `cargo test --test integration oidc_link`

use fred::interfaces::KeysInterface;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;
use vc_server::auth::oidc::link_key;

use super::helpers::{create_session_with_token, grant_step_up, make_admin, wait_for_lock_waiters};
use super::oidc_mock::{
    another_issuer, callback_response, change_issuer, client, create_user, follow, fresh, issue,
    link, setup, switch_and_provider_wait_for, Ctx, DESKTOP_RETURN,
};

/// Per-flow value the desktop puts in its return address.
const FLOW: &str = "perflowvalue_0123456789abc";

/// Start a link from `(sid, token)`; returns the provider URL.
async fn start_link(ctx: &Ctx, sid: Uuid, token: &str, desktop: bool) -> String {
    grant_step_up(&ctx.pool, sid, "identity.link", "").await;
    let mut query = vec![("response", "json".to_string())];
    if desktop {
        query.push(("redirect_uri", format!("{DESKTOP_RETURN}?flow={FLOW}")));
    }
    let resp = client()
        .get(format!(
            "{}/auth/me/identities/authorize/{}",
            ctx.server.url, ctx.slug
        ))
        .query(&query)
        .bearer_auth(token)
        .send()
        .await
        .expect("start link");
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.unwrap();
    assert_eq!(status, 200, "{body}");
    body["url"].as_str().unwrap().to_string()
}

/// Link `sub` up to the callback; returns the one-time code.
async fn proven(ctx: &Ctx, sid: Uuid, token: &str, sub: &str) -> String {
    let url = start_link(ctx, sid, token, true).await;
    issue(ctx, fresh(sub));
    let chain = follow(&url).await;
    chain
        .result
        .get("link_code")
        .unwrap_or_else(|| panic!("a link code, got {:?}", chain.result))
        .clone()
}

async fn redeem(ctx: &Ctx, token: &str, code: &str) -> (u16, Option<String>) {
    let resp = client()
        .post(format!("{}/auth/me/identities/link", ctx.server.url))
        .bearer_auth(token)
        .json(&json!({ "code": code }))
        .send()
        .await
        .expect("redeem");
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    (status, body["error"].as_str().map(str::to_string))
}

fn refused(status: u16, code: &str) -> (u16, Option<String>) {
    (status, Some(code.to_string()))
}

/// `(user, linked_while_elevated)` of every identity.
async fn identities(ctx: &Ctx) -> Vec<(Uuid, bool)> {
    sqlx::query_as("SELECT user_id, linked_while_elevated FROM user_identities ORDER BY created_at")
        .fetch_all(&ctx.pool)
        .await
        .unwrap()
}

async fn person(ctx: &Ctx) -> (Uuid, Uuid, String) {
    let user = create_user(&ctx.pool, true).await;
    let (sid, token) = create_session_with_token(&ctx.pool, &ctx.config, user).await;
    (user, sid, token)
}

/// The callback links nothing; the starting session's redemption does, once.
/// The desktop's return address still carries its per-flow value.
#[sqlx::test]
async fn the_starting_session_finishes_the_link(pool: PgPool) {
    let ctx = setup(&pool).await;
    let (user, sid, token) = person(&ctx).await;
    let url = start_link(&ctx, sid, &token, true).await;
    issue(&ctx, fresh("sub-link"));
    let chain = follow(&url).await;
    assert_eq!(chain.result.get("flow").map(String::as_str), Some(FLOW));
    assert!(!chain.result.contains_key("linked"));
    let code = chain.result["link_code"].clone();
    assert!(code.len() >= 43, "code has at least 256 bits");
    assert_eq!(identities(&ctx).await, vec![], "nothing linked yet");
    let redis = vc_server::db::create_redis_client(&ctx.config.redis_url)
        .await
        .unwrap();
    let ttl: i64 = redis.ttl(link_key(&code)).await.unwrap();
    assert!((1..=60).contains(&ttl), "ttl {ttl}");

    assert_eq!(redeem(&ctx, &token, &code).await, (204, None));
    assert_eq!(identities(&ctx).await, vec![(user, false)]);
    assert_eq!(
        redeem(&ctx, &token, &code).await,
        refused(400, "OIDC_LINK_INVALID"),
        "the code works once"
    );
}

/// The browser popup gets the code by `postMessage` on a page that is
/// neither cached nor sent as a referrer.
#[sqlx::test]
async fn the_popup_carries_only_the_code(pool: PgPool) {
    let ctx = setup(&pool).await;
    let (user, sid, token) = person(&ctx).await;
    let url = start_link(&ctx, sid, &token, false).await;
    issue(&ctx, fresh("sub-popup"));
    let resp = callback_response(&url).await;
    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.headers()["cache-control"], "no-store");
    assert_eq!(resp.headers()["referrer-policy"], "no-referrer");
    let html = resp.text().await.unwrap();
    assert!(html.contains("\"type\":\"oidc-link-callback\""), "{html}");
    assert!(html.contains("window.location.origin"), "{html}");
    assert!(!html.contains("sub-popup"), "{html}");
    let code = html
        .split("\"link_code\":\"")
        .nth(1)
        .and_then(|r| r.split('"').next())
        .expect("link code")
        .to_string();
    assert_eq!(identities(&ctx).await, vec![]);
    assert_eq!(redeem(&ctx, &token, &code).await, (204, None));
    assert_eq!(identities(&ctx).await, vec![(user, false)]);
}

/// A code is good only for the session that started the link: another
/// account and another session of the same account are refused, and the try
/// uses the code up.
#[sqlx::test]
async fn another_session_cannot_finish_the_link(pool: PgPool) {
    let ctx = setup(&pool).await;
    let (user, sid, token) = person(&ctx).await;
    let (_, _, stranger) = person(&ctx).await;
    let (_, other_session) = create_session_with_token(&ctx.pool, &ctx.config, user).await;
    for foreign in [&stranger, &other_session] {
        let code = proven(&ctx, sid, &token, "sub-foreign").await;
        assert_eq!(
            redeem(&ctx, foreign, &code).await,
            refused(400, "OIDC_LINK_INVALID")
        );
        assert_eq!(
            redeem(&ctx, &token, &code).await,
            refused(400, "OIDC_LINK_INVALID"),
            "used up"
        );
    }
    for code in ["never-issued", "", &"x".repeat(4096)] {
        assert_eq!(
            redeem(&ctx, &token, code).await,
            refused(400, "OIDC_LINK_INVALID")
        );
    }
    assert_eq!(identities(&ctx).await, vec![]);
}

/// The session must still be live and full, the account not banned and
/// provider sign-in switched on when the code is redeemed.
#[sqlx::test]
async fn the_session_is_checked_again_at_the_end(pool: PgPool) {
    let ctx = setup(&pool).await;

    let (_, sid, token) = person(&ctx).await;
    let code = proven(&ctx, sid, &token, "sub-ended").await;
    sqlx::query("UPDATE sessions SET ended_at = NOW(), end_reason = 'logout' WHERE id = $1")
        .bind(sid)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(redeem(&ctx, &token, &code).await.0, 401);

    let (_, sid, token) = person(&ctx).await;
    let code = proven(&ctx, sid, &token, "sub-chat-only").await;
    sqlx::query(
        "UPDATE sessions SET assurance = 'probation', auth_methods = '{qr}',
                authenticator_type = NULL, authenticator_id = NULL WHERE id = $1",
    )
    .bind(sid)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        redeem(&ctx, &token, &code).await,
        refused(403, "FULL_SESSION_REQUIRED")
    );

    let (user, sid, token) = person(&ctx).await;
    let code = proven(&ctx, sid, &token, "sub-banned").await;
    sqlx::query("INSERT INTO global_bans (user_id, banned_by, reason) VALUES ($1, $1, 'test')")
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        redeem(&ctx, &token, &code).await,
        refused(403, "ACCOUNT_BANNED")
    );

    let (_, sid, token) = person(&ctx).await;
    let code = proven(&ctx, sid, &token, "sub-off").await;
    let mut methods = vc_server::db::get_auth_methods_allowed(&pool)
        .await
        .unwrap();
    methods.oidc = false;
    vc_server::db::set_auth_methods_allowed(&pool, &methods, None)
        .await
        .unwrap();
    assert_eq!(
        redeem(&ctx, &token, &code).await,
        refused(403, "AUTH_METHOD_DISABLED")
    );
    assert_eq!(identities(&ctx).await, vec![]);
}

/// A session that ends while its redemption waits for the account lock links
/// nothing: the redemption reads the session under the lock.
#[sqlx::test]
async fn a_session_ended_meanwhile_links_nothing(pool: PgPool) {
    use vc_server::approvals::transition::lock_accounts;
    let ctx = setup(&pool).await;
    let (user, sid, token) = person(&ctx).await;
    let code = proven(&ctx, sid, &token, "sub-race").await;
    let mut holder = pool.begin().await.unwrap();
    lock_accounts(&mut holder, &[user]).await.unwrap();
    let ((status, _), ()) = tokio::join!(redeem(&ctx, &token, &code), async {
        wait_for_lock_waiters(&pool, 1).await;
        sqlx::query("UPDATE sessions SET ended_at = NOW(), end_reason = 'revoked' WHERE id = $1")
            .bind(sid)
            .execute(&mut *holder)
            .await
            .unwrap();
        holder.commit().await.unwrap();
    });
    assert_eq!(status, 401);
    assert_eq!(identities(&ctx).await, vec![]);
}

/// All that decides is read after the wait for the account lock: a switch
/// turned off, a provider changed or switched off and an elevation that ran
/// out meanwhile. The change is made in the database only, so the server's
/// loaded copy of the provider still has the old addresses.
#[sqlx::test]
async fn the_link_is_decided_after_the_lock_wait(pool: PgPool) {
    use vc_server::approvals::transition::lock_accounts;
    let ctx = setup(&pool).await;
    let (user, sid, token) = person(&ctx).await;
    let set_switch = |on: bool| {
        format!(
            "UPDATE server_config SET value = jsonb_set(value, '{{oidc}}', '{on}')
              WHERE key = 'auth_methods_allowed'"
        )
    };
    for (change, back, want) in [
        (
            set_switch(false),
            set_switch(true),
            refused(403, "AUTH_METHOD_DISABLED"),
        ),
        (
            "UPDATE oidc_providers SET enabled = false".to_string(),
            "UPDATE oidc_providers SET enabled = true".to_string(),
            refused(400, "OIDC_LINK_INVALID"),
        ),
        (
            "UPDATE oidc_providers SET issuer_url = 'https://moved.example'".to_string(),
            format!("UPDATE oidc_providers SET issuer_url = '{}'", ctx.issuer),
            refused(400, "OIDC_LINK_INVALID"),
        ),
    ] {
        let code = proven(&ctx, sid, &token, "sub-wait").await;
        let mut holder = pool.begin().await.unwrap();
        lock_accounts(&mut holder, &[user]).await.unwrap();
        let (answer, ()) = tokio::join!(redeem(&ctx, &token, &code), async {
            wait_for_lock_waiters(&pool, 1).await;
            sqlx::query(sqlx::AssertSqlSafe(change.clone()))
                .execute(&pool)
                .await
                .unwrap();
            holder.commit().await.unwrap();
        });
        assert_eq!(answer, want, "{change}");
        assert_eq!(identities(&ctx).await, vec![]);
        sqlx::query(sqlx::AssertSqlSafe(back))
            .execute(&pool)
            .await
            .unwrap();
    }

    make_admin(&pool, user).await;
    let elevate = |seconds: f64| {
        let pool = pool.clone();
        async move {
            sqlx::query("DELETE FROM elevated_sessions")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query(
                "INSERT INTO elevated_sessions (user_id, session_id, ip_address, elevated_at, expires_at, reason)
                 VALUES ($1, $2, '127.0.0.1'::inet, NOW(), clock_timestamp() + make_interval(secs => $3), 'test')",
            )
            .bind(user)
            .bind(sid)
            .bind(seconds)
            .execute(&pool)
            .await
            .unwrap();
        }
    };
    elevate(900.0).await;
    let code = proven(&ctx, sid, &token, "sub-wait").await;
    let mut holder = pool.begin().await.unwrap();
    lock_accounts(&mut holder, &[user]).await.unwrap();
    let (answer, ()) = tokio::join!(redeem(&ctx, &token, &code), async {
        // The redemption's transaction starts before the elevation runs out.
        wait_for_lock_waiters(&pool, 1).await;
        elevate(0.2).await;
        tokio::time::sleep(std::time::Duration::from_millis(400)).await;
        holder.commit().await.unwrap();
    });
    assert_eq!(answer, refused(403, "ELEVATION_REQUIRED"));
    assert_eq!(identities(&ctx).await, vec![]);
}

/// The switch and the provider cannot change between the decision on a link
/// and its row.
#[sqlx::test]
async fn a_link_holds_the_switch_and_the_provider(pool: PgPool) {
    let ctx = setup(&pool).await;
    let (user, sid, token) = person(&ctx).await;
    let code = proven(&ctx, sid, &token, "sub-hold").await;
    let answer =
        switch_and_provider_wait_for(&pool, "user_identities", redeem(&ctx, &token, &code)).await;
    assert_eq!(answer, (204, None));
    assert_eq!(identities(&ctx).await, vec![(user, false)]);
}

/// The provider's issuer changed between the callback and the redemption:
/// the proven identity is not the provider's any more. A new link records
/// the issuer that proved it.
#[sqlx::test]
async fn a_changed_issuer_ends_a_pending_link(pool: PgPool) {
    let ctx = setup(&pool).await;
    let (_, sid, token) = person(&ctx).await;
    let code = proven(&ctx, sid, &token, "sub-moved").await;
    let moved = another_issuer(&ctx).await;
    change_issuer(&ctx, &moved).await;
    assert_eq!(
        redeem(&ctx, &token, &code).await,
        refused(400, "OIDC_LINK_INVALID")
    );
    assert_eq!(identities(&ctx).await, vec![]);
    let code = proven(&ctx, sid, &token, "sub-moved").await;
    assert_eq!(redeem(&ctx, &token, &code).await, (204, None));
    let issuer: Option<String> = sqlx::query_scalar("SELECT issuer FROM user_identities")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(issuer, Some(moved));
}

/// A system admin finishes the link only from an elevated session, and the
/// identity records that.
#[sqlx::test]
async fn an_admin_finishes_only_while_elevated(pool: PgPool) {
    let ctx = setup(&pool).await;
    let (user, sid, token) = person(&ctx).await;
    make_admin(&pool, user).await;
    let elevate = || async {
        sqlx::query(
            "INSERT INTO elevated_sessions (user_id, session_id, ip_address, elevated_at, expires_at, reason)
             VALUES ($1, $2, '127.0.0.1'::inet, NOW(), NOW() + INTERVAL '15 minutes', 'test')",
        )
        .bind(user)
        .bind(sid)
        .execute(&pool)
        .await
        .unwrap();
    };
    elevate().await;
    let code = proven(&ctx, sid, &token, "sub-admin").await;
    sqlx::query("DELETE FROM elevated_sessions WHERE session_id = $1")
        .bind(sid)
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        redeem(&ctx, &token, &code).await,
        refused(403, "ELEVATION_REQUIRED")
    );
    assert_eq!(identities(&ctx).await, vec![]);

    elevate().await;
    let code = proven(&ctx, sid, &token, "sub-admin").await;
    assert_eq!(redeem(&ctx, &token, &code).await, (204, None));
    assert_eq!(identities(&ctx).await, vec![(user, true)]);
}

/// Linking what is linked already is a success; an identity of another
/// account and a second identity of the same provider are a conflict.
#[sqlx::test]
async fn conflicts_are_decided_at_the_end(pool: PgPool) {
    let ctx = setup(&pool).await;
    let (user, sid, token) = person(&ctx).await;
    let (other, _, _) = person(&ctx).await;

    // Linked elsewhere between the callback and the redemption.
    let code = proven(&ctx, sid, &token, "sub-taken").await;
    link(&ctx, other, "sub-taken").await;
    assert_eq!(
        redeem(&ctx, &token, &code).await,
        refused(409, "IDENTITY_ALREADY_LINKED")
    );
    // Linked elsewhere before: the callback says so at once.
    let url = start_link(&ctx, sid, &token, true).await;
    let chain = follow(&url).await;
    assert_eq!(
        chain.result.get("link_error").map(String::as_str),
        Some("IDENTITY_ALREADY_LINKED"),
        "{:?}",
        chain.result
    );

    let code = proven(&ctx, sid, &token, "sub-mine").await;
    assert_eq!(redeem(&ctx, &token, &code).await, (204, None));
    let code = proven(&ctx, sid, &token, "sub-mine").await;
    assert_eq!(redeem(&ctx, &token, &code).await, (204, None), "again");
    let code = proven(&ctx, sid, &token, "sub-second").await;
    assert_eq!(
        redeem(&ctx, &token, &code).await,
        refused(409, "IDENTITY_ALREADY_LINKED")
    );
    assert_eq!(
        identities(&ctx).await,
        vec![(other, false), (user, false)],
        "one identity each"
    );
}
