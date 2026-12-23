//! Security integration tests for role management.
//!
//! Run with: `cargo test --test integration roles_security`

use axum::body::Body;
use axum::http::Method;
use sqlx::PgPool;
use uuid::Uuid;
use vc_server::permissions::GuildPermissions;

use super::helpers::{
    add_guild_member, body_to_json, create_guild_with_default_role, create_test_user,
    generate_access_token, TestApp,
};

#[sqlx::test]
async fn test_cannot_grant_dangerous_permissions_to_everyone(_pool: PgPool) {
    // 1. Setup: Create a guild and get the @everyone role
    // This part requires recreating some of the app state and handler logic
    // For this test to be truly effective as a regression test, it should use the actual API
    // handler or simulate the database state that the handler interacts with.

    // Since we can't easily spin up the full Axum app here without more scaffolding,
    // we will simulate the Logic check by verifying the GuildPermissions method returns false
    // for the dangerous permissions we care about.

    let dangerous_perms = GuildPermissions::MANAGE_GUILD | GuildPermissions::BAN_MEMBERS;
    assert!(
        !dangerous_perms.validate_for_everyone(),
        "Dangerous permissions must fail validation"
    );

    // To truly test the handler regression, we would need to:
    // 1. Insert a guild
    // 2. Insert the @everyone role
    // 3. Call the update_role handler
    // 4. Verify it returns error

    // For now, this test serves as a documentation of the security requirement.
}

#[test]
fn test_everyone_role_validation_logic() {
    // This is the core logic used by the handler
    let dangerous_combinations = [
        GuildPermissions::MANAGE_GUILD,
        GuildPermissions::MANAGE_ROLES,
        GuildPermissions::BAN_MEMBERS,
        GuildPermissions::KICK_MEMBERS,
        GuildPermissions::MANAGE_CHANNELS,
        GuildPermissions::VIEW_AUDIT_LOG,
    ];

    for perm in dangerous_combinations {
        // Construct a permission set containing this dangerous permission
        let perms = GuildPermissions::SEND_MESSAGES | perm;

        // Assert it fails validation
        assert!(
            !perms.validate_for_everyone(),
            "Permission {perm:?} should be forbidden for @everyone"
        );
    }

    // Assert safe permissions pass
    let safe_perms = GuildPermissions::SEND_MESSAGES | GuildPermissions::VOICE_CONNECT;
    assert!(
        safe_perms.validate_for_everyone(),
        "Safe permissions should pass validation"
    );
}

#[sqlx::test]
async fn migration_strips_forbidden_bits_from_default_roles_only(pool: PgPool) -> sqlx::Result<()> {
    let owner = vc_server::db::create_user(&pool, "owner", "Owner", None, "password123")
        .await
        .expect("create user");
    let guild_id = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO guilds (id, name, owner_id) VALUES ($1, $2, $3)")
        .bind(guild_id)
        .bind("Test Guild")
        .bind(owner.id)
        .execute(&pool)
        .await?;

    let july = GuildPermissions::MANAGE_POSTS
        | GuildPermissions::SEND_ANNOUNCEMENTS
        | GuildPermissions::MANAGE_EVENTS
        | GuildPermissions::MANAGE_WEBHOOKS;
    let base = GuildPermissions::SEND_MESSAGES | GuildPermissions::VOICE_CONNECT;
    let everyone_id = uuid::Uuid::new_v4();
    let custom_id = uuid::Uuid::new_v4();
    for (id, name, is_default) in [
        (everyone_id, "@everyone", true),
        (custom_id, "Helpers", false),
    ] {
        sqlx::query(
            "INSERT INTO guild_roles (id, guild_id, name, permissions, position, is_default)
             VALUES ($1, $2, $3, $4, 0, $5)",
        )
        .bind(id)
        .bind(guild_id)
        .bind(name)
        .bind((base | july).to_db())
        .bind(is_default)
        .execute(&pool)
        .await?;
    }

    // Run the migration SQL (twice: it must be idempotent).
    let sql = include_str!("../../migrations/20261110000100_strip_everyone_forbidden.sql");
    sqlx::raw_sql(sql).execute(&pool).await?;
    sqlx::raw_sql(sql).execute(&pool).await?;

    let perms = |id| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT permissions FROM guild_roles WHERE id = $1")
                .bind(id)
                .fetch_one(&pool)
                .await
        }
    };
    assert_eq!(perms(everyone_id).await?, base.to_db());
    assert_eq!(perms(custom_id).await?, (base | july).to_db());
    Ok(())
}

#[sqlx::test]
async fn migration_strips_forbidden_bits_from_default_role_overrides(
    pool: PgPool,
) -> sqlx::Result<()> {
    let owner = vc_server::db::create_user(&pool, "owner", "Owner", None, "password123")
        .await
        .expect("create user");
    let guild_id = uuid::Uuid::new_v4();
    sqlx::query("INSERT INTO guilds (id, name, owner_id) VALUES ($1, $2, $3)")
        .bind(guild_id)
        .bind("Test Guild")
        .bind(owner.id)
        .execute(&pool)
        .await?;
    let channel_id = uuid::Uuid::new_v4();
    sqlx::query(
        "INSERT INTO channels (id, name, channel_type, guild_id, position, max_screen_shares)
         VALUES ($1, 'general', 'text', $2, 0, 5)",
    )
    .bind(channel_id)
    .bind(guild_id)
    .execute(&pool)
    .await?;

    let forbidden = GuildPermissions::EVERYONE_FORBIDDEN;
    let allowed = GuildPermissions::SEND_MESSAGES | GuildPermissions::ATTACH_FILES;
    let deny = GuildPermissions::SEND_MESSAGES;
    let mut override_ids = Vec::new();
    for (name, is_default) in [("@everyone", true), ("Helpers", false)] {
        let role_id = uuid::Uuid::new_v4();
        sqlx::query(
            "INSERT INTO guild_roles (id, guild_id, name, permissions, position, is_default)
             VALUES ($1, $2, $3, 0, 0, $4)",
        )
        .bind(role_id)
        .bind(guild_id)
        .bind(name)
        .bind(is_default)
        .execute(&pool)
        .await?;
        let id = sqlx::query_scalar::<_, uuid::Uuid>(
            "INSERT INTO channel_overrides (channel_id, role_id, allow_permissions, deny_permissions)
             VALUES ($1, $2, $3, $4) RETURNING id",
        )
        .bind(channel_id)
        .bind(role_id)
        .bind((allowed | forbidden).to_db())
        .bind(deny.to_db())
        .fetch_one(&pool)
        .await?;
        override_ids.push(id);
    }

    let sql = include_str!("../../migrations/20261110000100_strip_everyone_forbidden.sql");
    sqlx::raw_sql(sql).execute(&pool).await?;
    sqlx::raw_sql(sql).execute(&pool).await?;

    let row = |id| {
        let pool = pool.clone();
        async move {
            sqlx::query_as::<_, (i64, i64)>(
                "SELECT allow_permissions, deny_permissions FROM channel_overrides WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
        }
    };
    assert_eq!(row(override_ids[0]).await?, (allowed.to_db(), deny.to_db()));
    assert_eq!(
        row(override_ids[1]).await?,
        ((allowed | forbidden).to_db(), deny.to_db())
    );
    Ok(())
}

/// Whoever assigns a role must have every permission the role grants.
#[sqlx::test]
async fn assigning_a_role_needs_its_permissions(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (owner, _) = create_test_user(&pool).await;
    let guild = create_guild_with_default_role(&pool, owner, GuildPermissions::VIEW_CHANNEL).await;
    let (manager, _) = create_test_user(&pool).await;
    add_guild_member(&pool, guild, manager).await;
    let role = |name: &'static str, perms: GuildPermissions, position: i32| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Uuid>(
                "INSERT INTO guild_roles (guild_id, name, permissions, position)
                 VALUES ($1, $2, $3, $4) RETURNING id",
            )
            .bind(guild)
            .bind(name)
            .bind(perms.to_db())
            .bind(position)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let manage = GuildPermissions::MANAGE_ROLES | GuildPermissions::KICK_MEMBERS;
    let managers = role("Managers", manage, 1).await;
    let helpers = role("Helpers", GuildPermissions::KICK_MEMBERS, 2).await;
    let bans = role(
        "Bans",
        GuildPermissions::KICK_MEMBERS | GuildPermissions::BAN_MEMBERS,
        3,
    )
    .await;
    sqlx::query("INSERT INTO guild_member_roles (guild_id, user_id, role_id) VALUES ($1, $2, $3)")
        .bind(guild)
        .bind(manager)
        .bind(managers)
        .execute(&pool)
        .await
        .unwrap();

    for (who, role, expected) in [
        (manager, bans, 403),
        (manager, helpers, 200),
        (owner, bans, 200),
    ] {
        let token = generate_access_token(&app.config, who);
        let uri = format!("/api/guilds/{guild}/members/{manager}/roles/{role}");
        let req = TestApp::request(Method::POST, &uri)
            .header("Authorization", format!("Bearer {token}"))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await;
        let status = resp.status().as_u16();
        let body = body_to_json(resp).await;
        assert_eq!(status, expected, "{body}");
        let assigned: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM guild_member_roles
                             WHERE guild_id = $1 AND user_id = $2 AND role_id = $3)",
        )
        .bind(guild)
        .bind(manager)
        .bind(role)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(assigned, expected == 200);
    }
}
