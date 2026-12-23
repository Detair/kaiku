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
    // Refused before the sessions were touched: the person stays signed in.
    let session = generate_access_token(&app.config, owner);
    let (status, body) = call(&app, Method::GET, "/auth/me", &session, None).await;
    assert_eq!(status, 200, "{body}");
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

/// A token refresh holds its session and then writes rows that name the
/// account; the deletion waits for it without blocking those writes.
#[sqlx::test]
async fn worker_waits_for_a_session_in_use_without_a_deadlock(pool: PgPool) {
    let (user, _) = create_test_user(&pool).await;
    assert!(live_sessions(&pool, user).await > 0);
    make_due(&pool, user, 1).await;
    let mut refresh = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM sessions WHERE user_id = $1 FOR UPDATE")
        .bind(user)
        .execute(&mut *refresh)
        .await
        .unwrap();

    let (result, ()) = tokio::join!(process_pending_deletions(&pool, &None), async {
        wait_for_lock_waiters(&pool, 1).await;
        // The lock that a foreign key to the account takes.
        sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR KEY SHARE")
            .bind(user)
            .execute(&mut *refresh)
            .await
            .expect("no deadlock");
        refresh.commit().await.unwrap();
    });
    result.unwrap();
    assert!(!exists(&pool, "users", user).await);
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

/// Every foreign key to `users` states what happens when the person is
/// deleted (CASCADE, SET NULL or RESTRICT). The default NO ACTION makes a
/// deletion fail as soon as a row exists.
#[sqlx::test]
async fn foreign_keys_to_users_state_their_delete_rule(pool: PgPool) {
    let undecided: Vec<(String, String)> = sqlx::query_as(
        "SELECT conrelid::regclass::text, conname::text FROM pg_constraint
          WHERE contype = 'f' AND confrelid = 'users'::regclass AND confdeltype = 'a'
          ORDER BY 1, 2",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(undecided.is_empty(), "without ON DELETE: {undecided:?}");
}

/// A server's owner, and a deleted moderator who left an entry in every
/// list that names its author.
struct Traces {
    guild: Uuid,
    channel: Uuid,
    owner_token: String,
    emoji: Uuid,
    guild_page: Uuid,
    platform_page: Uuid,
}

async fn person_with_traces_deleted(pool: &PgPool, app: &TestApp, admin_token: &str) -> Traces {
    let (owner, _) = create_test_user(pool).await;
    let perms = GuildPermissions::VIEW_CHANNEL | GuildPermissions::SEND_MESSAGES;
    let guild = create_guild_with_default_role(pool, owner, perms).await;
    let channel = create_channel(pool, guild, "general").await;
    let (person, _) = create_test_user(pool).await;
    add_guild_member(pool, guild, person).await;

    let emoji = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO guild_emojis (id, guild_id, name, image_url, uploaded_by)
         VALUES ($1, $2, 'wave', '/api/files/emojis/wave.png', $3)",
    )
    .bind(emoji)
    .bind(guild)
    .bind(person)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO guild_filter_patterns (guild_id, pattern, created_by)
         VALUES ($1, 'forbiddenword', $2)",
    )
    .bind(guild)
    .bind(person)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO moderation_actions
             (guild_id, user_id, channel_id, action, matched_pattern, original_content)
         VALUES ($1, $2, $3, 'block', 'x', 'x')",
    )
    .bind(guild)
    .bind(person)
    .bind(channel)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO system_audit_log (actor_id, action) VALUES ($1, 'admin.test')")
        .bind(person)
        .execute(pool)
        .await
        .unwrap();
    let mut pages = Vec::new();
    for (guild_id, slug) in [(Some(guild), "rules"), (None, "terms")] {
        let page = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO pages (id, guild_id, title, slug, content, content_hash,
                                created_by, updated_by)
             VALUES ($1, $2, 'Page', $3, 'Text', 'hash', $4, $4)",
        )
        .bind(page)
        .bind(guild_id)
        .bind(slug)
        .bind(person)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO page_revisions
                 (page_id, revision_number, content, content_hash, title, created_by)
             VALUES ($1, 1, 'Text', 'hash', 'Page', $2)",
        )
        .bind(page)
        .bind(person)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO page_audit_log (page_id, action, actor_id) VALUES ($1, 'create', $2)",
        )
        .bind(page)
        .bind(person)
        .execute(pool)
        .await
        .unwrap();
        pages.push(page);
    }

    let uri = format!("/api/admin/users/{person}");
    let (status, body) = call(app, Method::DELETE, &uri, admin_token, None).await;
    assert_eq!(status, 200, "the person is deleted: {body}");
    Traces {
        guild,
        channel,
        owner_token: generate_access_token(&app.config, owner),
        emoji,
        guild_page: pages[0],
        platform_page: pages[1],
    }
}

#[sqlx::test]
async fn lists_load_after_their_author_was_deleted(pool: PgPool) {
    let (app, _, admin) = app_with_admin(&pool).await;
    let t = person_with_traces_deleted(&pool, &app, &admin).await;
    let (guild, owner) = (t.guild, &t.owner_token);

    // (who asks, route, pointer to the author field of the entry)
    let guild_api = format!("/api/guilds/{guild}");
    let cases = [
        (
            &admin,
            "/api/admin/audit-log?action=admin.test".to_string(),
            "/items/0/actor_id",
        ),
        (owner, format!("{guild_api}/emojis"), "/0/uploaded_by"),
        (
            owner,
            format!("{guild_api}/filters/patterns"),
            "/0/created_by",
        ),
        (
            owner,
            format!("{guild_api}/filters/log"),
            "/items/0/user_id",
        ),
        (
            owner,
            format!("{guild_api}/pages/by-slug/rules"),
            "/created_by",
        ),
        (
            owner,
            format!("{guild_api}/pages/{}/revisions", t.guild_page),
            "/0/created_by",
        ),
        (owner, "/api/pages/by-slug/terms".to_string(), "/updated_by"),
        (
            &admin,
            format!("/api/pages/{}/revisions/1", t.platform_page),
            "/created_by",
        ),
    ];
    let mut failed = Vec::new();
    for (token, uri, author) in &cases {
        let (status, body) = call(&app, Method::GET, uri, token, None).await;
        // The entry is there, without its author.
        if status != 200 || body.pointer(author) != Some(&Value::Null) {
            failed.push(format!("GET {uri}: {status} {body}"));
        }
    }
    assert!(failed.is_empty(), "{failed:#?}");
    for (token, uri) in [
        (owner, format!("{guild_api}/pages")),
        (&admin, "/api/pages".to_string()),
    ] {
        let (status, body) = call(&app, Method::GET, &uri, token, None).await;
        assert_eq!(status, 200, "GET {uri}: {body}");
        assert_eq!(body.as_array().map(Vec::len), Some(1), "GET {uri}: {body}");
    }
}

#[sqlx::test]
async fn word_filter_works_after_its_author_was_deleted(pool: PgPool) {
    let (app, _, admin) = app_with_admin(&pool).await;
    let t = person_with_traces_deleted(&pool, &app, &admin).await;
    let uri = format!("/api/messages/channel/{}", t.channel);
    let body = json!({"content": "a forbiddenword here"});
    let (status, body) = call(&app, Method::POST, &uri, &t.owner_token, Some(body)).await;
    assert_eq!(status, 403, "{body}");
}

/// An emoji whose uploader is gone belongs to nobody: members need
/// `MANAGE_GUILD` to change it.
#[sqlx::test]
async fn emoji_without_uploader_needs_manage_guild(pool: PgPool) {
    let (app, _, admin) = app_with_admin(&pool).await;
    let t = person_with_traces_deleted(&pool, &app, &admin).await;
    let (member, _) = create_test_user(&pool).await;
    add_guild_member(&pool, t.guild, member).await;
    let member = generate_access_token(&app.config, member);
    let uri = format!("/api/guilds/{}/emojis/{}", t.guild, t.emoji);

    let rename = || Some(json!({"name": "renamed"}));
    let (status, body) = call(&app, Method::PATCH, &uri, &member, rename()).await;
    assert_eq!(status, 403, "{body}");
    let (status, body) = call(&app, Method::DELETE, &uri, &member, None).await;
    assert_eq!(status, 403, "{body}");
    let (status, body) = call(&app, Method::PATCH, &uri, &t.owner_token, rename()).await;
    assert_eq!(status, 200, "{body}");
    let (status, body) = call(&app, Method::DELETE, &uri, &t.owner_token, None).await;
    assert_eq!(status, 204, "{body}");
}
