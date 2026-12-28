//! HTTP Integration Tests for Blocking Endpoints
//!
//! Tests the block/unblock API at the HTTP layer using `tower::ServiceExt::oneshot`.
//! Each test runs against a fresh per-test database provisioned by `#[sqlx::test]`,
//! so no manual row cleanup is required.
//!
//! Run with: `cargo test --test integration blocking -- --nocapture`

use axum::body::Body;
use axum::http::Method;
use sqlx::PgPool;
use uuid::Uuid;

use super::helpers::{
    body_to_json, create_dm_channel, create_friendship, create_test_user, generate_access_token,
    wait_for_lock_waiters, TestApp,
};

// ============================================================================
// Block / Unblock Tests
// ============================================================================

#[sqlx::test]
async fn test_block_user_success(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user_a, _) = create_test_user(&app.pool).await;
    let (user_b, _) = create_test_user(&app.pool).await;
    let token = generate_access_token(&app.config, user_a);

    let req = TestApp::request(Method::POST, &format!("/api/friends/{user_b}/block"))
        .header("Authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 200);

    let json = body_to_json(resp).await;
    assert_eq!(json["status"], "Blocked");
    assert_eq!(json["requester_id"], user_a.to_string());
    assert_eq!(json["addressee_id"], user_b.to_string());

    // Verify DB state
    let row = sqlx::query_scalar::<_, String>(
        "SELECT status::text FROM friendships WHERE requester_id = $1 AND addressee_id = $2",
    )
    .bind(user_a)
    .bind(user_b)
    .fetch_one(&app.pool)
    .await
    .expect("Friendship row should exist");
    assert_eq!(row, "blocked");
}

#[sqlx::test]
async fn test_block_user_requires_auth(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user_b, _) = create_test_user(&app.pool).await;

    let req = TestApp::request(Method::POST, &format!("/api/friends/{user_b}/block"))
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 401);
}

#[sqlx::test]
async fn test_block_self_fails(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user_a, _) = create_test_user(&app.pool).await;
    let token = generate_access_token(&app.config, user_a);

    let req = TestApp::request(Method::POST, &format!("/api/friends/{user_a}/block"))
        .header("Authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 400);

    let json = body_to_json(resp).await;
    assert_eq!(json["error"], "SELF_FRIEND_REQUEST");
}

#[sqlx::test]
async fn test_unblock_user_success(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user_a, _) = create_test_user(&app.pool).await;
    let (user_b, _) = create_test_user(&app.pool).await;
    let token = generate_access_token(&app.config, user_a);

    // First, block user_b
    let req = TestApp::request(Method::POST, &format!("/api/friends/{user_b}/block"))
        .header("Authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 200);

    // Now unblock
    let req = TestApp::request(Method::DELETE, &format!("/api/friends/{user_b}/block"))
        .header("Authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 200);

    // Verify friendship row is deleted
    let exists: bool = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM friendships WHERE requester_id = $1 AND addressee_id = $2)",
    )
    .bind(user_a)
    .bind(user_b)
    .fetch_one(&app.pool)
    .await
    .expect("Query should succeed");
    assert!(!exists, "Friendship row should be deleted after unblock");
}

#[sqlx::test]
async fn test_unblock_nonexistent_fails(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user_a, _) = create_test_user(&app.pool).await;
    let (user_b, _) = create_test_user(&app.pool).await;
    let token = generate_access_token(&app.config, user_a);

    // Unblock someone we haven't blocked
    let req = TestApp::request(Method::DELETE, &format!("/api/friends/{user_b}/block"))
        .header("Authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();

    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 404);

    let json = body_to_json(resp).await;
    assert_eq!(json["error"], "FRIENDSHIP_NOT_FOUND");
}

#[sqlx::test]
async fn test_block_prevents_friend_request(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user_a, _) = create_test_user(&app.pool).await;
    let (user_b, _) = create_test_user(&app.pool).await;
    let token_a = generate_access_token(&app.config, user_a);
    let token_b = generate_access_token(&app.config, user_b);

    // A blocks B
    let req = TestApp::request(Method::POST, &format!("/api/friends/{user_b}/block"))
        .header("Authorization", format!("Bearer {token_a}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 200);

    // B tries to send friend request to A — need A's username
    let username_a: String = sqlx::query_scalar("SELECT username FROM users WHERE id = $1")
        .bind(user_a)
        .fetch_one(&app.pool)
        .await
        .expect("User should exist");

    let req = TestApp::request(Method::POST, "/api/friends/request")
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {token_b}"))
        .body(Body::from(
            serde_json::json!({ "username": username_a }).to_string(),
        ))
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 403);

    let json = body_to_json(resp).await;
    assert_eq!(json["error"], "BLOCKED");
}

#[sqlx::test]
async fn test_block_prevents_dm_creation(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user_a, _) = create_test_user(&app.pool).await;
    let (user_b, _) = create_test_user(&app.pool).await;
    let token_a = generate_access_token(&app.config, user_a);
    let token_b = generate_access_token(&app.config, user_b);

    // A blocks B
    let req = TestApp::request(Method::POST, &format!("/api/friends/{user_b}/block"))
        .header("Authorization", format!("Bearer {token_a}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 200);

    // B tries to create DM with A
    let req = TestApp::request(Method::POST, "/api/dm")
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {token_b}"))
        .body(Body::from(
            serde_json::json!({ "participant_ids": [user_a] }).to_string(),
        ))
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 400);

    let json = body_to_json(resp).await;
    assert_eq!(json["error"], "VALIDATION_ERROR");
    assert!(
        json["message"]
            .as_str()
            .unwrap_or("")
            .contains("Cannot create DM"),
        "Expected block-related validation message, got: {}",
        json["message"]
    );
}

#[sqlx::test]
async fn test_block_prevents_message_in_dm(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user_a, _) = create_test_user(&app.pool).await;
    let (user_b, _) = create_test_user(&app.pool).await;
    let token_a = generate_access_token(&app.config, user_a);
    let token_b = generate_access_token(&app.config, user_b);

    // Create a DM channel between A and B (directly in DB)
    let channel_id = create_dm_channel(&app.pool, user_a, user_b).await;

    // A blocks B
    let req = TestApp::request(Method::POST, &format!("/api/friends/{user_b}/block"))
        .header("Authorization", format!("Bearer {token_a}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 200);

    // B tries to send a message in the DM
    let req = TestApp::request(Method::POST, &format!("/api/messages/channel/{channel_id}"))
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {token_b}"))
        .body(Body::from(
            serde_json::json!({ "content": "Hello!" }).to_string(),
        ))
        .unwrap();
    let resp = app.oneshot(req).await;
    assert_eq!(resp.status(), 403);

    let json = body_to_json(resp).await;
    assert_eq!(json["error"], "BLOCKED");
}

/// The Redis block cache expires; a block that exists only in Postgres must still
/// refuse DM sends in both directions.
#[sqlx::test]
async fn test_db_only_block_refuses_dm_send(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user_a, _) = create_test_user(&app.pool).await;
    let (user_b, _) = create_test_user(&app.pool).await;
    let token_a = generate_access_token(&app.config, user_a);
    let token_b = generate_access_token(&app.config, user_b);
    let channel_id = create_dm_channel(&app.pool, user_a, user_b).await;

    // A blocks B directly in the DB: no Redis cache entry exists.
    sqlx::query(
        "INSERT INTO friendships (requester_id, addressee_id, status) VALUES ($1, $2, 'blocked')",
    )
    .bind(user_a)
    .bind(user_b)
    .execute(&app.pool)
    .await
    .unwrap();

    for token in [&token_b, &token_a] {
        let req = TestApp::request(Method::POST, &format!("/api/messages/channel/{channel_id}"))
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::from(
                serde_json::json!({ "content": "Hello!" }).to_string(),
            ))
            .unwrap();
        let resp = app.oneshot(req).await;
        assert_eq!(resp.status(), 403);
        assert_eq!(body_to_json(resp).await["error"], "BLOCKED");
    }
}

// ============================================================================
// Blocks from both sides
// ============================================================================

/// `method` a friends route as `user`; returns the status and the body.
async fn friends_call(
    app: &TestApp,
    method: Method,
    path: &str,
    user: Uuid,
) -> (u16, serde_json::Value) {
    let token = generate_access_token(&app.config, user);
    let req = TestApp::request(method, &format!("/api/friends{path}"))
        .header("Authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = app.oneshot(req).await;
    (resp.status().as_u16(), body_to_json(resp).await)
}

async fn block(app: &TestApp, blocker: Uuid, target: Uuid) {
    let path = format!("/{target}/block");
    let (status, body) = friends_call(app, Method::POST, &path, blocker).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "Blocked");
    assert_eq!(body["requester_id"], blocker.to_string());
    assert_eq!(body["addressee_id"], target.to_string());
}

async fn unblock(app: &TestApp, blocker: Uuid, target: Uuid) {
    let path = format!("/{target}/block");
    let (status, body) = friends_call(app, Method::DELETE, &path, blocker).await;
    assert_eq!(status, 200, "{body}");
}

/// All rows between two users as `(requester, addressee, status)`, ordered.
async fn rows_between(pool: &PgPool, a: Uuid, b: Uuid) -> Vec<(Uuid, Uuid, String)> {
    sqlx::query_as(
        "SELECT requester_id, addressee_id, status::text FROM friendships
          WHERE requester_id IN ($1, $2) AND addressee_id IN ($1, $2)
          ORDER BY requester_id",
    )
    .bind(a)
    .bind(b)
    .fetch_all(pool)
    .await
    .unwrap()
}

fn blocked_row(blocker: Uuid, target: Uuid) -> (Uuid, Uuid, String) {
    (blocker, target, "blocked".to_string())
}

/// Neither side can write in their DM or send a friend request.
async fn assert_pair_is_blocked(app: &TestApp, dm: Uuid, a: Uuid, b: Uuid) {
    for (from, to) in [(a, b), (b, a)] {
        let token = generate_access_token(&app.config, from);
        let req = TestApp::request(Method::POST, &format!("/api/messages/channel/{dm}"))
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::from(r#"{"content":"Hello!"}"#))
            .unwrap();
        let resp = app.oneshot(req).await;
        assert_eq!(resp.status(), 403, "DM from {from}");
        assert_eq!(body_to_json(resp).await["error"], "BLOCKED");

        let username: String = sqlx::query_scalar("SELECT username FROM users WHERE id = $1")
            .bind(to)
            .fetch_one(&app.pool)
            .await
            .unwrap();
        let req = TestApp::request(Method::POST, "/api/friends/request")
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::from(
                serde_json::json!({ "username": username }).to_string(),
            ))
            .unwrap();
        let resp = app.oneshot(req).await;
        assert_eq!(resp.status(), 403, "friend request from {from}");
        assert_eq!(body_to_json(resp).await["error"], "BLOCKED");
    }
}

/// Each side owns its block: lifting one leaves the other in force, in
/// either order of blocking and unblocking.
#[sqlx::test]
async fn blocks_of_both_sides_are_independent(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    for first_lifts_first in [true, false] {
        let (a, _) = create_test_user(&pool).await;
        let (b, _) = create_test_user(&pool).await;
        let dm = create_dm_channel(&pool, a, b).await;

        block(&app, a, b).await;
        block(&app, b, a).await;
        let mut both = vec![blocked_row(a, b), blocked_row(b, a)];
        both.sort();
        assert_eq!(rows_between(&pool, a, b).await, both);
        assert_pair_is_blocked(&app, dm, a, b).await;

        let (lifts, keeps) = if first_lifts_first { (a, b) } else { (b, a) };
        unblock(&app, lifts, keeps).await;
        assert_eq!(
            rows_between(&pool, a, b).await,
            vec![blocked_row(keeps, lifts)]
        );
        assert_pair_is_blocked(&app, dm, a, b).await;
        let (_, list) = friends_call(&app, Method::GET, "/blocked", keeps).await;
        assert_eq!(list[0]["user_id"], lifts.to_string());
        let (_, list) = friends_call(&app, Method::GET, "/blocked", lifts).await;
        assert_eq!(list, serde_json::json!([]));
        // Only the own block can be lifted.
        let (status, body) =
            friends_call(&app, Method::DELETE, &format!("/{keeps}/block"), lifts).await;
        assert_eq!(status, 404, "{body}");

        unblock(&app, keeps, lifts).await;
        assert_eq!(rows_between(&pool, a, b).await, vec![]);
    }
}

/// Blocking someone twice keeps one row.
#[sqlx::test]
async fn blocking_again_keeps_the_block(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (a, _) = create_test_user(&pool).await;
    let (b, _) = create_test_user(&pool).await;
    block(&app, a, b).await;
    block(&app, a, b).await;
    assert_eq!(rows_between(&pool, a, b).await, vec![blocked_row(a, b)]);
}

/// A block replaces a friendship or request, whoever had started it.
#[sqlx::test]
async fn block_replaces_a_friendship_or_request(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    for status in ["accepted", "pending"] {
        for blocker_is_requester in [true, false] {
            let (a, _) = create_test_user(&pool).await;
            let (b, _) = create_test_user(&pool).await;
            create_friendship(&pool, a, b).await;
            sqlx::query("UPDATE friendships SET status = $3::friendship_status WHERE requester_id = $1 AND addressee_id = $2")
                .bind(a)
                .bind(b)
                .bind(status)
                .execute(&pool)
                .await
                .unwrap();
            let (blocker, target) = if blocker_is_requester { (a, b) } else { (b, a) };
            block(&app, blocker, target).await;
            assert_eq!(
                rows_between(&pool, a, b).await,
                vec![blocked_row(blocker, target)],
                "{status}, blocker is requester: {blocker_is_requester}"
            );
        }
    }
}

/// Both sides blocking at the same time end with both blocks.
#[sqlx::test]
async fn simultaneous_blocks_both_take_effect(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    for _ in 0..10 {
        let (a, _) = create_test_user(&pool).await;
        let (b, _) = create_test_user(&pool).await;
        create_friendship(&pool, a, b).await;
        tokio::join!(block(&app, a, b), block(&app, b, a));
        let mut both = vec![blocked_row(a, b), blocked_row(b, a)];
        both.sort();
        assert_eq!(rows_between(&pool, a, b).await, both);
    }
}

/// A block that arrives while a friend request of the other side is being
/// stored leaves no request behind.
#[sqlx::test]
async fn block_during_a_friend_request_ends_blocked(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (a, _) = create_test_user(&pool).await;
    let (b, username) = create_test_user(&pool).await;
    let token = generate_access_token(&app.config, a);
    // The request's insert takes a moment.
    sqlx::raw_sql(
        "CREATE FUNCTION slow_request() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN PERFORM pg_sleep(0.5); RETURN NEW; END $$;
         CREATE TRIGGER slow_request BEFORE INSERT ON friendships
             FOR EACH ROW WHEN (NEW.status = 'pending') EXECUTE FUNCTION slow_request();",
    )
    .execute(&pool)
    .await
    .unwrap();

    let request = async {
        let req = TestApp::request(Method::POST, "/api/friends/request")
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::from(
                serde_json::json!({ "username": username }).to_string(),
            ))
            .unwrap();
        assert_eq!(app.oneshot(req).await.status(), 200);
    };
    let block_meanwhile = async {
        while !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                             WHERE datname = current_database() AND wait_event = 'PgSleep')",
        )
        .fetch_one(&pool)
        .await
        .unwrap()
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        block(&app, b, a).await;
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(request, block_meanwhile)
    })
    .await
    .expect("both calls answer");
    assert_eq!(rows_between(&pool, a, b).await, vec![blocked_row(b, a)]);
}

/// Requests that saw the row before it became a block leave the block alone.
#[sqlx::test]
async fn friend_actions_never_touch_a_block(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    for (status, method, action) in [
        ("accepted", Method::DELETE, ""),
        ("pending", Method::POST, "/reject"),
        ("pending", Method::POST, "/accept"),
    ] {
        let (a, _) = create_test_user(&pool).await;
        let (b, _) = create_test_user(&pool).await;
        let id = create_friendship(&pool, a, b).await;
        sqlx::query("UPDATE friendships SET status = $2::friendship_status WHERE id = $1")
            .bind(id)
            .bind(status)
            .execute(&pool)
            .await
            .unwrap();
        // The row becomes a block while the request is under way.
        let mut blocking = pool.begin().await.unwrap();
        sqlx::query("UPDATE friendships SET status = 'blocked' WHERE id = $1")
            .bind(id)
            .execute(&mut *blocking)
            .await
            .unwrap();
        let path = format!("/{id}{action}");
        let ((code, body), ()) = tokio::join!(friends_call(&app, method, &path, b), async {
            wait_for_lock_waiters(&pool, 1).await;
            blocking.commit().await.unwrap();
        });
        assert_eq!(code, 404, "{path}: {body}");
        assert_eq!(body["error"], "FRIENDSHIP_NOT_FOUND");
        assert_eq!(rows_between(&pool, a, b).await, vec![blocked_row(a, b)]);
    }
}

// ============================================================================
// Group DMs follow the same block rule as 1:1 DMs
// ============================================================================

async fn db_block(pool: &PgPool, blocker: uuid::Uuid, blocked: uuid::Uuid) {
    sqlx::query(
        "INSERT INTO friendships (requester_id, addressee_id, status) VALUES ($1, $2, 'blocked')",
    )
    .bind(blocker)
    .bind(blocked)
    .execute(pool)
    .await
    .unwrap();
}

async fn create_dm(
    app: &TestApp,
    token: &str,
    participants: &[uuid::Uuid],
) -> (u16, serde_json::Value) {
    let req = TestApp::request(Method::POST, "/api/dm")
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {token}"))
        .body(Body::from(
            serde_json::json!({ "participant_ids": participants }).to_string(),
        ))
        .unwrap();
    let resp = app.oneshot(req).await;
    let status = resp.status().as_u16();
    (status, body_to_json(resp).await)
}

/// Inviting someone who blocked you into a group DM is refused like a 1:1 DM.
#[sqlx::test]
async fn group_dm_with_user_who_blocked_caller_is_refused(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (caller, _) = create_test_user(&pool).await;
    let (blocker, _) = create_test_user(&pool).await;
    let (friend, _) = create_test_user(&pool).await;
    db_block(&pool, blocker, caller).await;
    let token = generate_access_token(&app.config, caller);

    let (status, json) = create_dm(&app, &token, &[blocker, friend]).await;
    assert_eq!(status, 400);
    assert!(json["message"]
        .as_str()
        .unwrap_or("")
        .contains("Cannot create DM"));
    let groups: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM channels WHERE channel_type = 'dm'")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(groups, 0);
}

/// Inviting someone you blocked is refused too.
#[sqlx::test]
async fn group_dm_with_user_caller_blocked_is_refused(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (caller, _) = create_test_user(&pool).await;
    let (blocked, _) = create_test_user(&pool).await;
    let (friend, _) = create_test_user(&pool).await;
    db_block(&pool, caller, blocked).await;
    let token = generate_access_token(&app.config, caller);

    let (status, _) = create_dm(&app, &token, &[friend, blocked]).await;
    assert_eq!(status, 400);
}

/// A block between two invited people is theirs: the caller may still
/// create the group (it would reveal a third party's block otherwise).
///
/// Regression guard: passes on the code before this change too (group DMs ignored all blocks
/// before; pins that only caller and invitee blocks count).
#[sqlx::test]
async fn group_dm_ignores_blocks_between_other_participants(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (caller, _) = create_test_user(&pool).await;
    let (b, _) = create_test_user(&pool).await;
    let (c, _) = create_test_user(&pool).await;
    db_block(&pool, b, c).await;
    let token = generate_access_token(&app.config, caller);

    let (status, _) = create_dm(&app, &token, &[b, c]).await;
    assert_eq!(status, 201);
}

/// A 1:1 DM is also refused when only Postgres knows the block.
#[sqlx::test]
async fn dm_with_db_only_block_is_refused(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (caller, _) = create_test_user(&pool).await;
    let (blocker, _) = create_test_user(&pool).await;
    db_block(&pool, blocker, caller).await;
    let token = generate_access_token(&app.config, caller);

    let (status, _) = create_dm(&app, &token, &[blocker]).await;
    assert_eq!(status, 400);
}
