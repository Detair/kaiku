//! Admin user management handlers (list, create, details, ban, delete, export, bulk).

#![allow(clippy::used_underscore_binding)]

use std::fmt::Write;
use std::net::SocketAddr;

use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use chrono::{DateTime, Utc};
use serde::Serialize;
use tracing::warn;
use uuid::Uuid;
use validator::Validate;

use super::error::AdminError;
use super::queries;
use super::shared::{escape_csv, DeleteResponse, PaginatedResponse, PaginationParams};
use super::types::{
    BulkActionFailure, BulkBanRequest, BulkBanResponse, CreateUserRequest, ElevatedAdmin,
    GlobalBanRequest, SystemAdminUser,
};
use crate::api::AppState;
use crate::governance;
use crate::permissions::queries::write_audit_log;
use crate::ws::{broadcast_admin_event, ServerEvent};

/// User summary for admin listing.
#[derive(Debug, Serialize, utoipa::ToSchema)]
#[allow(clippy::struct_excessive_bools)]
pub struct UserSummary {
    pub id: Uuid,
    pub username: String,
    pub display_name: String,
    pub email: Option<String>,
    pub avatar_url: Option<String>,
    pub created_at: DateTime<Utc>,
    pub is_banned: bool,
    /// The "Kaiku" system account (C28); it is never listed, so always false.
    pub is_system: bool,
    /// A system admin (C27 admin views).
    pub is_admin: bool,
    pub may_approve: bool,
}

/// User guild membership info for detail view.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct UserGuildMembership {
    pub guild_id: Uuid,
    pub guild_name: String,
    pub guild_icon_url: Option<String>,
    pub joined_at: DateTime<Utc>,
    pub is_owner: bool,
}

/// Detailed user information response.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct UserDetailsResponse {
    pub id: Uuid,
    pub username: String,
    pub display_name: String,
    pub email: Option<String>,
    pub avatar_url: Option<String>,
    pub created_at: DateTime<Utc>,
    pub is_banned: bool,
    pub last_login: Option<DateTime<Utc>>,
    pub guild_count: i64,
    pub guilds: Vec<UserGuildMembership>,
    /// Sign-in state (C27 "Admin setup": admin user views).
    #[serde(flatten)]
    pub security: super::security::UserSecurityView,
}

/// Global ban response.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BanResponse {
    pub banned: bool,
    pub user_id: Uuid,
}

/// List all users with pagination and optional search.
///
/// `GET /api/admin/users`
#[utoipa::path(
    get,
    path = "/api/admin/users",
    tag = "admin",
    params(PaginationParams),
    responses((status = 200, body = PaginatedResponse<UserSummary>)),
    security(("bearer_auth" = []))
)]
#[tracing::instrument(skip(state))]
pub async fn list_users(
    State(state): State<AppState>,
    Extension(_admin): Extension<SystemAdminUser>,
    Query(params): Query<PaginationParams>,
) -> Result<Json<PaginatedResponse<UserSummary>>, AdminError> {
    // Clamp limit to reasonable bounds
    let limit = params.limit.clamp(1, 100);
    let offset = params.offset.max(0);

    // Prepare search pattern if provided
    let search_pattern = params
        .search
        .as_ref()
        .map(|s| format!("%{}%", s.to_lowercase()));

    let total = queries::count_users_filtered(&state.db, search_pattern.as_deref()).await?;
    let users =
        queries::list_users_filtered(&state.db, limit, offset, search_pattern.as_deref()).await?;

    let ids: Vec<Uuid> = users.iter().map(|u| u.0).collect();
    let roles: std::collections::HashMap<Uuid, (bool, bool)> = sqlx::query_as::<_, (Uuid, bool, bool)>(
        "SELECT u.id, EXISTS (SELECT 1 FROM system_admins sa WHERE sa.user_id = u.id), u.may_approve
           FROM users u WHERE u.id = ANY($1)",
    )
    .bind(&ids)
    .fetch_all(&state.db)
    .await?
    .into_iter()
    .map(|(id, a, m)| (id, (a, m)))
    .collect();
    let items: Vec<UserSummary> = users
        .into_iter()
        .map(
            |(id, username, display_name, email, avatar_url, created_at, is_banned)| {
                let (is_admin, may_approve) = roles.get(&id).copied().unwrap_or_default();
                UserSummary {
                    id,
                    username,
                    display_name,
                    email,
                    avatar_url,
                    created_at,
                    is_banned,
                    is_system: false,
                    is_admin,
                    may_approve,
                }
            },
        )
        .collect();

    Ok(Json(PaginatedResponse {
        items,
        total,
        limit,
        offset,
    }))
}

/// Most servers an admin-created account can join at once (C23).
const MAX_GUILD_IDS: usize = 10;

/// Create a passwordless local account (C27): the member then gets a phone
/// set up by an admin (F5c) or a passkey.
///
/// `POST /api/admin/users`
///
/// Works regardless of the registration policy. The new user must set their
/// own password at first sign-in (`password_change_required`).
#[utoipa::path(
    post,
    path = "/api/admin/users",
    tag = "admin",
    request_body = CreateUserRequest,
    responses(
        (status = 201, description = "User created", body = UserSummary),
        (status = 400, description = "Validation failed"),
        (status = 403, description = "Not a system admin or session not elevated"),
        (status = 409, description = "Username already taken"),
    ),
    security(("bearer_auth" = []))
)]
#[tracing::instrument(skip(state, body), fields(username = %body.username))]
pub async fn create_user(
    State(state): State<AppState>,
    Extension(admin): Extension<SystemAdminUser>,
    Extension(_elevated): Extension<ElevatedAdmin>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<CreateUserRequest>,
) -> Result<(StatusCode, Json<UserSummary>), AdminError> {
    // C23: the servers list answers VALIDATION_ERROR like an unknown server.
    if body.guild_ids.len() > MAX_GUILD_IDS {
        return Err(AdminError::InvalidRequest(format!(
            "guild_ids: at most {MAX_GUILD_IDS} servers"
        )));
    }
    body.validate()
        .map_err(|e| AdminError::Validation(crate::validation::format_validation_errors(&e)))?;

    let display_name = body.display_name.as_deref().unwrap_or(&body.username);
    crate::presence::validate_unicode_text(display_name, 64)
        .map_err(|e| AdminError::Validation(format!("display_name: {e}")))?;

    // Accounts are passwordless now (C27): a temporary password is refused.
    if body.temporary_password.is_some() {
        return Err(AdminError::Validation(
            "temporary_password: no longer supported; set up a phone instead".into(),
        ));
    }

    // Deduplicated and sorted: a stable lock order across concurrent joins.
    let guild_ids: Vec<Uuid> = body
        .guild_ids
        .iter()
        .copied()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();

    // Existence check, insert, memberships and audit entry commit together: a
    // failure must not leave an account behind (a retry would then hit 409).
    let mut tx = state.db.begin().await?;
    if !guild_ids.is_empty() {
        let existing = queries::count_existing_guilds(&mut *tx, &guild_ids).await?;
        if usize::try_from(existing).ok() != Some(guild_ids.len()) {
            return Err(AdminError::UnknownServer);
        }
    }
    let (id, username, display_name, email, avatar_url, created_at, is_banned) =
        queries::insert_admin_created_user(&mut *tx, &body.username, display_name)
            .await?
            .ok_or_else(|| AdminError::Conflict("Username already taken".to_string()))?;
    if let Some(contact) = body.recovery_contact_id {
        let ctx = crate::auth::ctx::AuthCtx::from(&state);
        crate::auth::recovery_contact::set_tx(
            &mut tx,
            &ctx,
            id,
            Some(contact),
            crate::auth::recovery_contact::ContactActor::Admin(admin.user_id),
        )
        .await?;
    }

    // An admin-added member is active right away, never pending screening.
    // A guild deleted after the existence check above makes the insert fail
    // on its foreign key, which surfaces as a 500 and rolls everything back;
    // that race is accepted.
    for guild_id in &guild_ids {
        join_guild(&state, &mut tx, *guild_id, id).await?;
    }

    // Never include the temporary password in the audit entry.
    let ip_address = addr.ip().to_string();
    write_audit_log(
        &mut *tx,
        admin.user_id,
        "admin.users.create",
        Some("user"),
        Some(id),
        Some(serde_json::json!({
            "username": username,
            "display_name": display_name,
            "guild_ids": guild_ids,
        })),
        Some(&ip_address),
    )
    .await?;
    tx.commit().await?;

    // Best effort, as after an invite join: read state can be rebuilt on
    // channel access, so a failure here never fails the request.
    for guild_id in &guild_ids {
        if let Err(err) =
            crate::guild::members::initialize_channel_read_state(&state.db, *guild_id, id).await
        {
            tracing::error!(
                ?err,
                guild_id = %guild_id,
                user_id = %id,
                "Failed to initialize channel read state for admin-created account"
            );
        }
    }

    tracing::info!(admin_id = %admin.user_id, user_id = %id, "Admin created user account");

    Ok((
        StatusCode::CREATED,
        Json(UserSummary {
            id,
            username,
            display_name,
            email,
            avatar_url,
            created_at,
            is_banned,
            is_system: false,
            is_admin: false,
            may_approve: false,
        }),
    ))
}

/// Add a freshly created account to a guild inside the creation transaction.
///
/// Serialises with other joins to the same guild and honours the member limit,
/// like an invite join. Membership is always `active` (screening is for
/// self-joins; the admin vouches for the account).
async fn join_guild(
    state: &AppState,
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    guild_id: Uuid,
    user_id: Uuid,
) -> Result<(), AdminError> {
    let guild_err = |e: crate::guild::GuildError| {
        tracing::error!(error = ?e, %guild_id, "Admin-created account guild join failed");
        AdminError::Internal("Failed to add account to server".to_string())
    };
    crate::guild::queries::invites::lock_member_join(tx, guild_id)
        .await
        .map_err(guild_err)?;
    let members = crate::guild::queries::invites::count_guild_members_tx(tx, guild_id)
        .await
        .map_err(guild_err)?;
    if members >= state.config.max_members_per_guild {
        return Err(AdminError::InvalidRequest(format!(
            "server has reached the maximum number of members ({})",
            state.config.max_members_per_guild
        )));
    }
    crate::guild::queries::invites::insert_member_idempotent(tx, guild_id, user_id, false)
        .await
        .map_err(guild_err)?;
    Ok(())
}

/// Get detailed user information.
///
/// `GET /api/admin/users/:id/details`
#[utoipa::path(
    get,
    path = "/api/admin/users/{id}/details",
    tag = "admin",
    params(("id" = Uuid, Path, description = "User ID")),
    responses((status = 200, body = UserDetailsResponse)),
    security(("bearer_auth" = []))
)]
#[tracing::instrument(skip(state))]
pub async fn get_user_details(
    State(state): State<AppState>,
    Extension(_admin): Extension<SystemAdminUser>,
    Path(user_id): Path<Uuid>,
) -> Result<Json<UserDetailsResponse>, AdminError> {
    // Get basic user info
    let user = queries::get_user_details(&state.db, user_id)
        .await?
        .ok_or_else(|| AdminError::NotFound("User not found".to_string()))?;

    // Get last login from sessions table
    let last_login = queries::get_user_last_login(&state.db, user_id).await?;

    // Get guild memberships
    let guild_memberships = queries::list_user_guild_memberships(&state.db, user_id).await?;

    let guilds: Vec<UserGuildMembership> = guild_memberships
        .into_iter()
        .map(|row| UserGuildMembership {
            guild_id: row.guild_id,
            guild_name: row.guild_name,
            guild_icon_url: row.guild_icon_url,
            joined_at: row.joined_at,
            is_owner: row.is_owner,
        })
        .collect();

    let security = {
        let ctx = crate::auth::ctx::AuthCtx::from(&state);
        let mut conn = state.db.acquire().await?;
        super::security::security_view(&mut conn, &ctx, user_id, _admin.user_id).await?
    };
    Ok(Json(UserDetailsResponse {
        security,
        id: user.id,
        username: user.username,
        display_name: user.display_name,
        email: user.email,
        avatar_url: user.avatar_url,
        created_at: user.created_at,
        is_banned: user.is_banned,
        last_login,
        guild_count: guilds.len() as i64,
        guilds,
    }))
}

/// Global ban a user.
///
/// `POST /api/admin/users/:id/ban`
#[utoipa::path(
    post,
    path = "/api/admin/users/{id}/ban",
    tag = "admin",
    params(("id" = Uuid, Path, description = "User ID")),
    request_body = GlobalBanRequest,
    responses((status = 200, description = "User banned", body = BanResponse)),
    security(("bearer_auth" = []))
)]
#[tracing::instrument(skip(state))]
pub async fn ban_user(
    State(state): State<AppState>,
    Extension(admin): Extension<SystemAdminUser>,
    Extension(_elevated): Extension<ElevatedAdmin>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(user_id): Path<Uuid>,
    Json(body): Json<GlobalBanRequest>,
) -> Result<Json<BanResponse>, AdminError> {
    // Check user exists and get username
    let username = queries::find_user(&state.db, user_id)
        .await?
        .map(|(_, name)| name)
        .ok_or_else(|| AdminError::NotFound("User".to_string()))?;

    // Cannot ban yourself
    if user_id == admin.user_id {
        return Err(AdminError::Validation("Cannot ban yourself".to_string()));
    }

    // Create or update the ban and delete every session of the user in one
    // transaction, audit it, then end the sessions (tokens and every open
    // socket stop now). The ban and its audit entry are durable before Valkey
    // is involved: every request re-checks the ban, so a Valkey failure (500)
    // cannot undo it, and a retry is safe.
    let mut tx = state.db.begin().await?;
    // B.7 rule 1: the accounts first, so a sign-in holding the subject's
    // lock commits before (its session is ended here) or sees the ban.
    crate::approvals::transition::lock_accounts(&mut tx, &[admin.user_id, user_id]).await?;
    queries::upsert_global_ban(
        &mut tx,
        user_id,
        admin.user_id,
        &body.reason,
        body.expires_at,
    )
    .await?;
    end_all_sessions_tx(&state, &mut tx, user_id).await?;
    let ((), bumped) = crate::ws::access::bump_after(
        crate::ws::access::AccessChange::UserBanned { user_id },
        tx.commit(),
    )
    .await?;
    crate::ws::access::access_changed(&state, bumped).await;

    // Log the action
    let ip_address = addr.ip().to_string();
    write_audit_log(
        &state.db,
        admin.user_id,
        "admin.users.ban",
        Some("user"),
        Some(user_id),
        Some(serde_json::json!({"reason": body.reason, "expires_at": body.expires_at})),
        Some(&ip_address),
    )
    .await?;

    // Broadcast admin event
    if let Err(e) = broadcast_admin_event(
        &state.redis,
        &ServerEvent::AdminUserBanned {
            user_id,
            username: username.clone(),
        },
    )
    .await
    {
        warn!(user_id = %user_id, error = %e, "Failed to broadcast user ban event");
    }

    Ok(Json(BanResponse {
        banned: true,
        user_id,
    }))
}

/// Remove global ban from a user.
///
/// `DELETE /api/admin/users/:id/ban`
#[utoipa::path(
    delete,
    path = "/api/admin/users/{id}/ban",
    tag = "admin",
    params(("id" = Uuid, Path, description = "User ID")),
    responses(
        (status = 200, description = "User unbanned", body = BanResponse),
        (status = 404, description = "User or ban not found"),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state))]
pub async fn unban_user(
    State(state): State<AppState>,
    Extension(admin): Extension<SystemAdminUser>,
    Extension(_elevated): Extension<ElevatedAdmin>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(user_id): Path<Uuid>,
) -> Result<Json<BanResponse>, AdminError> {
    // Get username for the event
    let username = queries::get_username(&state.db, user_id)
        .await?
        .unwrap_or_else(|| "Unknown".to_string());

    let deleted = queries::delete_global_ban(&state.db, user_id).await?;

    if deleted == 0 {
        return Err(AdminError::NotFound("Ban".to_string()));
    }

    // Log the action
    let ip_address = addr.ip().to_string();
    write_audit_log(
        &state.db,
        admin.user_id,
        "admin.users.unban",
        Some("user"),
        Some(user_id),
        None,
        Some(&ip_address),
    )
    .await?;

    // Broadcast admin event
    if let Err(e) = broadcast_admin_event(
        &state.redis,
        &ServerEvent::AdminUserUnbanned {
            user_id,
            username: username.clone(),
        },
    )
    .await
    {
        warn!(user_id = %user_id, error = %e, "Failed to broadcast user unban event");
    }

    Ok(Json(BanResponse {
        banned: false,
        user_id,
    }))
}

/// Ban multiple users at once.
///
/// `POST /api/admin/users/bulk-ban`
#[utoipa::path(
    post,
    path = "/api/admin/users/bulk-ban",
    tag = "admin",
    request_body = BulkBanRequest,
    responses((status = 200, body = BulkBanResponse)),
    security(("bearer_auth" = []))
)]
#[tracing::instrument(skip(state))]
pub async fn bulk_ban_users(
    State(state): State<AppState>,
    Extension(admin): Extension<ElevatedAdmin>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Json(body): Json<BulkBanRequest>,
) -> Result<Json<BulkBanResponse>, AdminError> {
    // Validate request
    if body.user_ids.is_empty() {
        return Err(AdminError::Validation("No user IDs provided".to_string()));
    }
    if body.user_ids.len() > 100 {
        return Err(AdminError::Validation(
            "Cannot ban more than 100 users at once".to_string(),
        ));
    }
    if body.reason.trim().is_empty() {
        return Err(AdminError::Validation("Reason is required".to_string()));
    }

    let mut banned_count = 0;
    let mut already_banned = 0;
    let mut failed: Vec<BulkActionFailure> = Vec::new();
    let ip_address = addr.ip().to_string();

    for user_id in &body.user_ids {
        // Check if user exists
        if !queries::user_exists(&state.db, *user_id).await? {
            failed.push(BulkActionFailure {
                id: *user_id,
                reason: "User not found".to_string(),
            });
            continue;
        }

        // Check if already banned. Its sockets are told again, so repeating a
        // bulk ban after a Valkey failure still closes them.
        if queries::is_user_banned(&state.db, *user_id).await? {
            already_banned += 1;
            if retell_banned(&state, *user_id).await.is_err() {
                failed.push(BulkActionFailure {
                    id: *user_id,
                    reason: "Banned, but open connections could not be closed; retry".to_string(),
                });
            }
            continue;
        }

        // Ban the user (durable first), then end their sessions
        let bumped = match ban_and_end_sessions(&state, *user_id, admin.user_id, &body).await {
            Ok(bumped) => bumped,
            Err(e) => {
                tracing::error!(user_id = %user_id, error = %e, "Bulk ban failed");
                failed.push(BulkActionFailure {
                    id: *user_id,
                    reason: "Internal error".to_string(),
                });
                continue;
            }
        };
        crate::ws::access::access_changed(&state, bumped).await;
        banned_count += 1;
    }

    // Log the bulk action
    write_audit_log(
        &state.db,
        admin.user_id,
        "admin.users.bulk_ban",
        Some("user"),
        None,
        Some(serde_json::json!({
            "user_count": body.user_ids.len(),
            "banned_count": banned_count,
            "already_banned": already_banned,
            "failed_count": failed.len(),
            "reason": body.reason
        })),
        Some(&ip_address),
    )
    .await?;

    Ok(Json(BulkBanResponse {
        banned_count,
        already_banned,
        failed,
    }))
}

/// Permanently delete a user and all associated data.
///
/// Refused while the user owns servers: those are deleted on their own first.
///
/// `DELETE /api/admin/users/:id`
#[utoipa::path(
    delete,
    path = "/api/admin/users/{id}",
    tag = "admin",
    params(("id" = Uuid, Path, description = "User ID")),
    responses(
        (status = 200, description = "User deleted", body = DeleteResponse),
        (status = 409, description = "The user owns servers (`OWNS_GUILDS` with `guilds: [{id, name}]`); nothing was changed"),
    ),
    security(("bearer_auth" = []))
)]
#[tracing::instrument(skip(state))]
pub async fn delete_user(
    State(state): State<AppState>,
    Extension(admin): Extension<SystemAdminUser>,
    Extension(_elevated): Extension<ElevatedAdmin>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Path(user_id): Path<Uuid>,
) -> Result<Json<DeleteResponse>, AdminError> {
    // Check user exists and get username
    let username = queries::find_user(&state.db, user_id)
        .await?
        .map(|(_, name)| name)
        .ok_or_else(|| AdminError::NotFound("User".to_string()))?;

    // Cannot delete yourself
    if user_id == admin.user_id {
        return Err(AdminError::Validation("Cannot delete yourself".to_string()));
    }

    // End every session (revocation order: their sockets close after the
    // commit), then delete the user (cascades to guild_members, messages,
    // sessions, global_bans, etc.), in one transaction.
    let mut tx = state.db.begin().await?;
    // B.7 rule 1: the accounts before the sessions (ending the sessions and
    // then deleting the user row was sessions → users, the reverse of every
    // transition, and deadlocked with them).
    crate::approvals::transition::lock_accounts(&mut tx, &[admin.user_id, user_id]).await?;
    // Before anything changes: a server is never deleted along with its owner.
    let guilds = governance::queries::lock_owned_guilds(&mut tx, user_id).await?;
    if !guilds.is_empty() {
        return Err(AdminError::OwnsGuilds(guilds));
    }
    crate::auth::revocation::end_all_sessions_tx(
        &mut tx,
        &crate::auth::ctx::AuthCtx::from(&state),
        user_id,
        None,
        crate::auth::revocation::EndReason::AccountDeleted,
    )
    .await
    .map_err(|e| AdminError::Internal(e.to_string()))?;
    let (deleted, keys) = match queries::delete_user(&mut tx, user_id).await {
        Err(e) if queries::is_guild_owner_violation(&e) => {
            drop(tx);
            let guilds = governance::queries::list_owned_guilds(&state.db, user_id).await?;
            return Err(AdminError::OwnsGuilds(guilds));
        }
        result => result?,
    };
    if deleted == 0 {
        return Err(AdminError::NotFound("User".to_string()));
    }
    // The account's memberships, roles and conversations go with it: open
    // connections are fenced in the poll in which the delete commits (its
    // sessions ended above, so its sockets close as well), and it leaves
    // voice.
    let ((), bumped) = crate::ws::access::bump_after(
        crate::ws::access::AccessChange::AccountDeleted { user_id },
        tx.commit(),
    )
    .await?;
    crate::ws::access::access_changed(&state, bumped).await;
    // The user's files were queued in the transaction; delete them now.
    crate::chat::storage_cleanup::spawn_drain(&state, keys);

    // Log the action
    let ip_address = addr.ip().to_string();
    write_audit_log(
        &state.db,
        admin.user_id,
        "admin.users.delete",
        Some("user"),
        Some(user_id),
        Some(serde_json::json!({"username": username})),
        Some(&ip_address),
    )
    .await?;

    // Broadcast admin event
    if let Err(e) = broadcast_admin_event(
        &state.redis,
        &ServerEvent::AdminUserDeleted {
            user_id,
            username: username.clone(),
        },
    )
    .await
    {
        warn!(user_id = %user_id, error = %e, "Failed to broadcast user delete event");
    }

    Ok(Json(DeleteResponse {
        deleted: true,
        id: user_id,
    }))
}

/// Export users to CSV.
///
/// `GET /api/admin/users/export`
#[utoipa::path(
    get,
    path = "/api/admin/users/export",
    tag = "admin",
    responses((status = 200, description = "CSV file download")),
    security(("bearer_auth" = []))
)]
#[tracing::instrument(skip(state))]
pub async fn export_users_csv(
    State(state): State<AppState>,
    Extension(_admin): Extension<SystemAdminUser>,
    Query(params): Query<PaginationParams>,
) -> Result<impl IntoResponse, AdminError> {
    // Build search condition (use empty string to match all if no search)
    let search_pattern = params
        .search
        .as_ref()
        .map(|s| format!("%{}%", s.to_lowercase()));

    // Query all matching users (no pagination for export)
    let users = queries::export_users(&state.db, search_pattern.as_deref()).await?;

    // Build CSV content
    let mut csv = String::from("id,username,display_name,email,created_at,is_banned\n");
    for user in users {
        writeln!(
            csv,
            "{},{},{},{},{},{}",
            user.id,
            escape_csv(&user.username),
            escape_csv(&user.display_name),
            escape_csv(&user.email.unwrap_or_default()),
            user.created_at.format("%Y-%m-%d %H:%M:%S"),
            user.is_banned
        )
        .expect("write to String is infallible");
    }

    Ok((
        [
            (header::CONTENT_TYPE, "text/csv; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"users_export.csv\"",
            ),
        ],
        csv,
    ))
}

/// End every session of `user_id` in the caller's ban transaction, in the
/// revocation order (B.4): `ended_at`, denylist, NOTIFY; the caller commits.
async fn end_all_sessions_tx(
    state: &AppState,
    conn: &mut sqlx::PgConnection,
    user_id: Uuid,
) -> Result<Vec<Uuid>, AdminError> {
    crate::auth::revocation::end_all_sessions_tx(
        conn,
        &crate::auth::ctx::AuthCtx::from(state),
        user_id,
        None,
        crate::auth::revocation::EndReason::Ban,
    )
    .await
    .map_err(|e| AdminError::Internal(e.to_string()))
}

/// An already banned user: tell every open socket again (a repeated bulk
/// ban after a failure still closes them).
async fn retell_banned(state: &AppState, user_id: Uuid) -> Result<(), AdminError> {
    let mut tx = state.db.begin().await?;
    crate::approvals::transition::lock_accounts(&mut tx, &[user_id]).await?;
    end_all_sessions_tx(state, &mut tx, user_id).await?;
    tx.commit().await?;
    Ok(())
}

/// Bulk-ban step for one user: insert the ban and end the user's sessions
/// in one transaction.
async fn ban_and_end_sessions(
    state: &AppState,
    user_id: Uuid,
    banned_by: Uuid,
    body: &BulkBanRequest,
) -> Result<crate::ws::access::Bumped, AdminError> {
    let mut tx = state.db.begin().await?;
    crate::approvals::transition::lock_accounts(&mut tx, &[banned_by, user_id]).await?;
    queries::insert_global_ban(&mut tx, user_id, banned_by, &body.reason, body.expires_at).await?;
    end_all_sessions_tx(state, &mut tx, user_id).await?;
    let ((), bumped) = crate::ws::access::bump_after(
        crate::ws::access::AccessChange::UserBanned { user_id },
        tx.commit(),
    )
    .await?;
    Ok(bumped)
}
