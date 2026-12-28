//! HTTP Integration Tests for Channel CRUD
//!
//! Tests channel creation, validation, permission-gated update/delete,
//! and not-found handling.
//!
//! Each test runs against a fresh per-test database provisioned by
//! `#[sqlx::test]`, so no manual cleanup is required.
//!
//! Run with: `cargo test --test integration channels_http -- --nocapture`

use axum::body::Body;
use axum::http::Method;
use sqlx::PgPool;
use uuid::Uuid;
use vc_server::permissions::GuildPermissions;

use super::helpers::{body_to_json, create_test_user, generate_access_token, TestApp};

// ============================================================================
// Channel CRUD
// ============================================================================

#[sqlx::test]
async fn test_create_channel_success(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user_id, _) = create_test_user(&app.pool).await;
    let token = generate_access_token(&app.config, user_id);
    let perms = GuildPermissions::VIEW_CHANNEL | GuildPermissions::SEND_MESSAGES;
    let guild_id = super::helpers::create_guild_with_default_role(&app.pool, user_id, perms).await;

    let body = serde_json::json!({
        "name": "new-channel",
        "channel_type": "text",
        "guild_id": guild_id,
    });
    let req = TestApp::request(Method::POST, "/api/channels")
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(Body::from(serde_json::to_string(&body).unwrap()))
        .unwrap();

    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 201, "Channel creation should return 201");

    let json = body_to_json(resp).await;
    assert!(json["id"].is_string(), "Response should have id");
    assert_eq!(json["name"], "new-channel");
    assert_eq!(json["channel_type"], "text");
    assert_eq!(json["guild_id"], guild_id.to_string());
}

#[sqlx::test]
async fn test_create_channel_validation_errors(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user_id, _) = create_test_user(&app.pool).await;
    let token = generate_access_token(&app.config, user_id);
    let perms = GuildPermissions::VIEW_CHANNEL | GuildPermissions::SEND_MESSAGES;
    let guild_id = super::helpers::create_guild_with_default_role(&app.pool, user_id, perms).await;

    // Empty name → 400
    let body = serde_json::json!({
        "name": "",
        "channel_type": "text",
        "guild_id": guild_id,
    });
    let req = TestApp::request(Method::POST, "/api/channels")
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(Body::from(serde_json::to_string(&body).unwrap()))
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 400, "Empty name should return 400");

    // Invalid channel_type → 400
    let body = serde_json::json!({
        "name": "valid-name",
        "channel_type": "invalid_type",
        "guild_id": guild_id,
    });
    let req = TestApp::request(Method::POST, "/api/channels")
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(Body::from(serde_json::to_string(&body).unwrap()))
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 400, "Invalid channel type should return 400");

    // Voice channel with user_limit=100 → 400 (max is 99)
    let body = serde_json::json!({
        "name": "voice-channel",
        "channel_type": "voice",
        "guild_id": guild_id,
        "user_limit": 100,
    });
    let req = TestApp::request(Method::POST, "/api/channels")
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(Body::from(serde_json::to_string(&body).unwrap()))
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(
        resp.status(),
        400,
        "Voice channel with user_limit=100 should return 400"
    );
}

#[sqlx::test]
async fn test_update_channel_requires_manage_channels(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (owner_id, _) = create_test_user(&app.pool).await;
    let (member_id, _) = create_test_user(&app.pool).await;
    let token_owner = generate_access_token(&app.config, owner_id);
    let token_member = generate_access_token(&app.config, member_id);

    // @everyone has VIEW_CHANNEL + SEND_MESSAGES but NOT MANAGE_CHANNELS
    let perms = GuildPermissions::VIEW_CHANNEL | GuildPermissions::SEND_MESSAGES;
    let guild_id = super::helpers::create_guild_with_default_role(&app.pool, owner_id, perms).await;
    super::helpers::add_guild_member(&app.pool, guild_id, member_id).await;
    let channel_id = super::helpers::create_channel(&app.pool, guild_id, "perm-update-test").await;

    let body = serde_json::json!({ "name": "renamed-by-member" });

    // Member without MANAGE_CHANNELS → 403
    let req = TestApp::request(Method::PATCH, &format!("/api/channels/{channel_id}"))
        .header("Authorization", format!("Bearer {token_member}"))
        .header("Content-Type", "application/json")
        .body(Body::from(serde_json::to_string(&body).unwrap()))
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(
        resp.status(),
        403,
        "Member without MANAGE_CHANNELS should get 403"
    );

    // Owner can always update (owner bypass)
    let body = serde_json::json!({ "name": "renamed-by-owner" });
    let req = TestApp::request(Method::PATCH, &format!("/api/channels/{channel_id}"))
        .header("Authorization", format!("Bearer {token_owner}"))
        .header("Content-Type", "application/json")
        .body(Body::from(serde_json::to_string(&body).unwrap()))
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 200, "Owner should be able to update");

    let json = body_to_json(resp).await;
    assert_eq!(json["name"], "renamed-by-owner");
}

#[sqlx::test]
async fn test_delete_channel_requires_manage_channels(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (owner_id, _) = create_test_user(&app.pool).await;
    let (member_id, _) = create_test_user(&app.pool).await;
    let token_owner = generate_access_token(&app.config, owner_id);
    let token_member = generate_access_token(&app.config, member_id);

    // @everyone has VIEW_CHANNEL + SEND_MESSAGES but NOT MANAGE_CHANNELS
    let perms = GuildPermissions::VIEW_CHANNEL | GuildPermissions::SEND_MESSAGES;
    let guild_id = super::helpers::create_guild_with_default_role(&app.pool, owner_id, perms).await;
    super::helpers::add_guild_member(&app.pool, guild_id, member_id).await;
    let channel_id = super::helpers::create_channel(&app.pool, guild_id, "perm-delete-test").await;

    // Member without MANAGE_CHANNELS → 403
    let req = TestApp::request(Method::DELETE, &format!("/api/channels/{channel_id}"))
        .header("Authorization", format!("Bearer {token_member}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(
        resp.status(),
        403,
        "Member without MANAGE_CHANNELS should get 403"
    );

    // Owner can always delete (owner bypass)
    let req = TestApp::request(Method::DELETE, &format!("/api/channels/{channel_id}"))
        .header("Authorization", format!("Bearer {token_owner}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 204, "Owner should be able to delete");
}

#[sqlx::test]
async fn test_get_channel_not_found(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user_id, _) = create_test_user(&app.pool).await;
    let token = generate_access_token(&app.config, user_id);

    let fake_id = Uuid::now_v7();
    let req = TestApp::request(Method::GET, &format!("/api/channels/{fake_id}"))
        .header("Authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await;
    // require_channel_access returns Forbidden for non-existent channels
    // (deliberate: avoids leaking channel existence)
    assert!(
        resp.status() == 403 || resp.status() == 404,
        "Non-existent channel should return 403 or 404, got {}",
        resp.status()
    );
}

/// A direct message belongs to no server: the channel management routes do
/// not know it, and its messages and participants stay as they are.
#[sqlx::test]
async fn direct_messages_are_not_managed_as_channels(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, _) = create_test_user(&pool).await;
    let (peer, _) = create_test_user(&pool).await;
    let token = generate_access_token(&app.config, user);
    let dm = super::helpers::create_dm_channel(&pool, user, peer).await;
    let message = super::helpers::insert_message(&pool, dm, peer, "Hello").await;
    let name: String = sqlx::query_scalar("SELECT name FROM channels WHERE id = $1")
        .bind(dm)
        .fetch_one(&pool)
        .await
        .unwrap();

    let uri = format!("/api/channels/{dm}");
    for (method, uri, body) in [
        (
            Method::PATCH,
            uri.clone(),
            serde_json::json!({"name": "renamed", "topic": "changed"}),
        ),
        (Method::DELETE, uri.clone(), serde_json::Value::Null),
    ] {
        let req = TestApp::request(method.clone(), &uri)
            .header("Authorization", format!("Bearer {token}"))
            .header("Content-Type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = app.oneshot(req).await;
        assert_eq!(resp.status(), 404, "{method} {uri}");
        assert_eq!(
            body_to_json(resp).await["error"],
            "CHANNEL_NOT_FOUND",
            "{method} {uri}"
        );
    }

    let (kept, topic): (String, Option<String>) =
        sqlx::query_as("SELECT name, topic FROM channels WHERE id = $1")
            .bind(dm)
            .fetch_one(&pool)
            .await
            .expect("the direct message still exists");
    assert_eq!((kept, topic), (name, None));
    let messages: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE id = $1")
        .bind(message)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(messages, 1);
    let mut people: Vec<Uuid> =
        sqlx::query_scalar("SELECT user_id FROM dm_participants WHERE channel_id = $1")
            .bind(dm)
            .fetch_all(&pool)
            .await
            .unwrap();
    people.sort();
    let mut expected = vec![user, peer];
    expected.sort();
    assert_eq!(people, expected);
}

/// The channel member API had no effect on access and is gone: adding,
/// removing and listing (the list showed a table nothing writes any more).
#[sqlx::test]
async fn channel_member_write_routes_are_gone(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (owner, _) = super::helpers::create_test_user(&pool).await;
    let guild = super::helpers::create_guild_with_default_role(
        &pool,
        owner,
        vc_server::permissions::GuildPermissions::VIEW_CHANNEL,
    )
    .await;
    let channel = super::helpers::create_channel(&pool, guild, "general").await;
    let token = super::helpers::generate_access_token(&app.config, owner);
    let add = TestApp::request(Method::POST, &format!("/api/channels/{channel}/members"))
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(Body::from(
            serde_json::json!({ "user_id": owner }).to_string(),
        ))
        .unwrap();
    assert_eq!(app.oneshot(add).await.status(), 404);
    let list = TestApp::request(Method::GET, &format!("/api/channels/{channel}/members"))
        .header("Authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(app.oneshot(list).await.status(), 404);
    let remove = TestApp::request(
        Method::DELETE,
        &format!("/api/channels/{channel}/members/{owner}"),
    )
    .header("Authorization", format!("Bearer {token}"))
    .body(Body::empty())
    .unwrap();
    assert_eq!(app.oneshot(remove).await.status(), 404);
}
