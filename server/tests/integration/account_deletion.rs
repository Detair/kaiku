//! Deleting a person: the admin route, the worker for due account
//! deletions, and what stays readable afterwards.
//!
//! Run with: `cargo test --test integration account_deletion`

use axum::body::Body;
use axum::http::Method;
use serde_json::{json, Value};
use sqlx::PgPool;
use uuid::Uuid;
use vc_server::governance::deletion::process_pending_deletions;
use vc_server::permissions::GuildPermissions;

use super::helpers::{
    add_guild_member, body_to_json_lenient, create_channel, create_elevated_session, create_guild,
    create_guild_with_default_role, create_test_user, generate_access_token, make_admin,
    wait_for_lock_waiters, TestApp,
};

async fn call(
    app: &TestApp,
    method: Method,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let req = super::helpers::login::peer_request(method, uri)
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(body.map_or_else(Body::empty, |b| Body::from(b.to_string())))
        .unwrap();
    let resp = app.oneshot(req).await;
    let status = resp.status().as_u16();
    (status, body_to_json_lenient(resp).await)
}

/// An app with an elevated admin; returns the admin's id and token.
async fn app_with_admin(pool: &PgPool) -> (TestApp, Uuid, String) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (admin, _) = create_test_user(pool).await;
    make_admin(pool, admin).await;
    let token = create_elevated_session(pool, &app.config, admin).await;
    (app, admin, token)
}

async fn exists(pool: &PgPool, table: &str, id: Uuid) -> bool {
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT EXISTS (SELECT 1 FROM {table} WHERE id = $1)"
    )))
    .bind(id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn live_sessions(pool: &PgPool, user_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE user_id = $1 AND ended_at IS NULL")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Schedule a deletion that is due since `hours` hours.
async fn make_due(pool: &PgPool, user_id: Uuid, hours: i32) {
    sqlx::query(
        "UPDATE users SET deletion_requested_at = NOW() - INTERVAL '31 days',
                          deletion_scheduled_at = NOW() - make_interval(hours => $2)
          WHERE id = $1",
    )
    .bind(user_id)
    .bind(hours)
    .execute(pool)
    .await
    .unwrap();
}

// ============================================================================
// DELETE /api/admin/users/{id}
// ============================================================================

#[sqlx::test]
async fn admin_delete_of_a_server_owner_is_refused_and_changes_nothing(pool: PgPool) {
    let (app, _, token) = app_with_admin(&pool).await;
    let (owner, _) = create_test_user(&pool).await;
    let guild = create_guild(&pool, owner).await;
    let channel = create_channel(&pool, guild, "general").await;
    let name: String = sqlx::query_scalar("SELECT name FROM guilds WHERE id = $1")
        .bind(guild)
        .fetch_one(&pool)
        .await
        .unwrap();
    let sessions = live_sessions(&pool, owner).await;
    assert!(sessions > 0);

    let uri = format!("/api/admin/users/{owner}");
    let (status, body) = call(&app, Method::DELETE, &uri, &token, None).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], "OWNS_GUILDS");
    assert_eq!(body["guilds"], json!([{"id": guild, "name": name}]));
    assert!(body["message"].as_str().unwrap().contains(&name), "{body}");
    assert_eq!(body.as_object().unwrap().len(), 3, "{body}");

    assert!(exists(&pool, "users", owner).await);
    assert!(exists(&pool, "guilds", guild).await);
    assert!(exists(&pool, "channels", channel).await);
    assert_eq!(live_sessions(&pool, owner).await, sessions);
    // The session still works.
    let own = generate_access_token(&app.config, owner);
    assert_eq!(call(&app, Method::GET, "/auth/me", &own, None).await.0, 200);

    // Without the server the person can be deleted.
    sqlx::query("DELETE FROM guilds WHERE id = $1")
        .bind(guild)
        .execute(&pool)
        .await
        .unwrap();
    let (status, body) = call(&app, Method::DELETE, &uri, &token, None).await;
    assert_eq!(status, 200, "{body}");
    assert!(!exists(&pool, "users", owner).await);
}

/// A server that the person creates while the deletion runs counts too.
#[sqlx::test]
async fn admin_delete_waits_for_a_server_that_is_being_created(pool: PgPool) {
    let (app, _, token) = app_with_admin(&pool).await;
    let (owner, _) = create_test_user(&pool).await;
    let guild = Uuid::now_v7();
    let mut creation = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO guilds (id, name, owner_id) VALUES ($1, 'New server', $2)")
        .bind(guild)
        .bind(owner)
        .execute(&mut *creation)
        .await
        .unwrap();
    let sessions = live_sessions(&pool, owner).await;

    let uri = format!("/api/admin/users/{owner}");
    let ((status, body), ()) =
        tokio::join!(call(&app, Method::DELETE, &uri, &token, None), async {
            wait_for_lock_waiters(&pool, 1).await;
            creation.commit().await.unwrap();
        });
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["guilds"], json!([{"id": guild, "name": "New server"}]));
    assert!(exists(&pool, "guilds", guild).await);
    assert_eq!(live_sessions(&pool, owner).await, sessions);
}

/// The foreign key is the last safeguard; its refusal has the same answer.
#[sqlx::test]
async fn admin_delete_maps_the_foreign_key_to_the_same_answer(pool: PgPool) {
    let (app, _, token) = app_with_admin(&pool).await;
    let (owner, _) = create_test_user(&pool).await;
    // A test-only trigger: a server appears after the check.
    sqlx::raw_sql(
        "CREATE FUNCTION late_guild() RETURNS trigger AS $$
         BEGIN
             INSERT INTO guilds (name, owner_id) VALUES ('Late server', OLD.id);
             RETURN OLD;
         END $$ LANGUAGE plpgsql;
         CREATE TRIGGER late_guild BEFORE DELETE ON users
             FOR EACH ROW EXECUTE FUNCTION late_guild();",
    )
    .execute(&pool)
    .await
    .unwrap();
    let uri = format!("/api/admin/users/{owner}");
    let (status, body) = call(&app, Method::DELETE, &uri, &token, None).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["error"], "OWNS_GUILDS");
    assert!(body["guilds"].is_array(), "{body}");
    assert!(exists(&pool, "users", owner).await);
}

// ============================================================================
// Worker for due account deletions
// ============================================================================

#[sqlx::test]
async fn worker_keeps_a_server_owner_and_deletes_the_next_account(pool: PgPool) {
    let (owner, _) = create_test_user(&pool).await;
    let (other, _) = create_test_user(&pool).await;
    let guild = create_guild(&pool, owner).await;
    make_due(&pool, owner, 2).await;
    make_due(&pool, other, 1).await;

    process_pending_deletions(&pool, &None).await.unwrap();

    assert!(exists(&pool, "guilds", guild).await);
    let scheduled: Option<bool> =
        sqlx::query_scalar("SELECT deletion_scheduled_at IS NOT NULL FROM users WHERE id = $1")
            .bind(owner)
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(scheduled, Some(true), "the owner's schedule stays");
    assert!(!exists(&pool, "users", other).await);
}

#[sqlx::test]
async fn worker_goes_on_after_an_account_that_fails(pool: PgPool) {
    let (failing, _) = create_test_user(&pool).await;
    let (other, _) = create_test_user(&pool).await;
    make_due(&pool, failing, 2).await;
    make_due(&pool, other, 1).await;
    // A test-only failure for one account.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "CREATE FUNCTION refuse_delete() RETURNS trigger AS $$
         BEGIN
             RAISE EXCEPTION 'refused';
         END $$ LANGUAGE plpgsql;
         CREATE TRIGGER refuse_delete BEFORE DELETE ON users
             FOR EACH ROW WHEN (OLD.id = '{failing}')
             EXECUTE FUNCTION refuse_delete();"
    )))
    .execute(&pool)
    .await
    .unwrap();

    let _ = process_pending_deletions(&pool, &None).await;

    assert!(exists(&pool, "users", failing).await);
    assert!(!exists(&pool, "users", other).await);
}

#[sqlx::test]
async fn worker_respects_a_cancel_that_commits_first(pool: PgPool) {
    let (user, _) = create_test_user(&pool).await;
    make_due(&pool, user, 1).await;
    let mut cancel = pool.begin().await.unwrap();
    sqlx::query(
        "UPDATE users SET deletion_requested_at = NULL, deletion_scheduled_at = NULL
          WHERE id = $1",
    )
    .bind(user)
    .execute(&mut *cancel)
    .await
    .unwrap();

    let (result, ()) = tokio::join!(process_pending_deletions(&pool, &None), async {
        wait_for_lock_waiters(&pool, 1).await;
        cancel.commit().await.unwrap();
    });
    result.unwrap();
    assert!(exists(&pool, "users", user).await, "the account stays");
}

/// A cancel that arrives while the deletion is running does not report
/// success.
#[sqlx::test]
async fn cancel_during_the_deletion_reports_no_pending_deletion(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (owner, _) = create_test_user(&pool).await;
    let guild = create_guild(&pool, owner).await;
    let (user, _) = create_test_user(&pool).await;
    add_guild_member(&pool, guild, user).await;
    make_due(&pool, user, 1).await;
    let token = generate_access_token(&app.config, user);

    // Hold the deletion inside its transaction (at a row it cascades to).
    let mut blocker = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM guild_members WHERE user_id = $1 FOR UPDATE")
        .bind(user)
        .execute(&mut *blocker)
        .await
        .unwrap();
    let cancel = async {
        wait_for_lock_waiters(&pool, 1).await;
        let uri = "/api/me/delete-account/cancel";
        call(&app, Method::POST, uri, &token, None).await
    };
    let release = async {
        wait_for_lock_waiters(&pool, 2).await;
        blocker.commit().await.unwrap();
    };
    let (result, (status, body), ()) =
        tokio::join!(process_pending_deletions(&pool, &None), cancel, release);
    result.unwrap();
    assert_eq!(status, 404, "{body}");
    assert!(!exists(&pool, "users", user).await);
}

// ============================================================================
// After the deletion
// ============================================================================
