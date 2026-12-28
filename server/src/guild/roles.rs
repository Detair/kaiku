//! Guild role management handlers.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use thiserror::Error;
use uuid::Uuid;
use validator::Validate;

use super::queries::roles as queries;
use super::types::{CreateRoleRequest, RoleResponse, UpdateRoleRequest};
use crate::api::AppState;
use crate::auth::AuthUser;
use crate::permissions::{
    can_manage_role, require_guild_permission, GuildPermissions, PermissionError,
};

// ============================================================================
// Error Type
// ============================================================================

#[derive(Debug, Error)]
pub enum RoleError {
    #[error("Role not found")]
    NotFound,

    #[error("Not a member of this guild")]
    NotMember,

    #[error("{0}")]
    Permission(#[from] PermissionError),

    #[error("Validation failed: {0}")]
    Validation(String),

    #[error("Limit exceeded: {0}")]
    LimitExceeded(String),

    #[error("Database error")]
    Database(#[from] sqlx::Error),
}

impl IntoResponse for RoleError {
    fn into_response(self) -> Response {
        if let Self::Database(db_err) = &self {
            tracing::error!(error = %db_err, "Guild role database operation failed");
        }
        let (status, body) = match &self {
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                serde_json::json!({"error": "ROLE_NOT_FOUND", "message": "Role not found"}),
            ),
            Self::NotMember => (
                StatusCode::FORBIDDEN,
                serde_json::json!({"error": "NOT_MEMBER", "message": "Not a member of this guild"}),
            ),
            Self::Permission(e) => {
                let body = match e {
                    PermissionError::MissingPermission(p) => serde_json::json!({
                        "error": "MISSING_PERMISSION",
                        "required": format!("{:?}", p),
                        "message": e.to_string()
                    }),
                    PermissionError::RoleHierarchy {
                        actor_position,
                        target_position,
                    } => serde_json::json!({
                        "error": "ROLE_HIERARCHY",
                        "your_position": actor_position,
                        "target_position": target_position,
                        "message": e.to_string()
                    }),
                    PermissionError::CannotEscalate(p) => serde_json::json!({
                        "error": "CANNOT_ESCALATE",
                        "attempted": format!("{:?}", p),
                        "message": e.to_string()
                    }),
                    PermissionError::NotGuildMember => serde_json::json!({
                        "error": "NOT_MEMBER",
                        "message": e.to_string()
                    }),
                    _ => serde_json::json!({
                        "error": "PERMISSION_DENIED",
                        "message": e.to_string()
                    }),
                };
                (StatusCode::FORBIDDEN, body)
            }
            Self::Validation(msg) => (
                StatusCode::BAD_REQUEST,
                serde_json::json!({"error": "VALIDATION_ERROR", "message": msg}),
            ),
            Self::LimitExceeded(msg) => (
                StatusCode::FORBIDDEN,
                serde_json::json!({"error": "LIMIT_EXCEEDED", "message": msg}),
            ),
            Self::Database(_) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                serde_json::json!({"error": "INTERNAL_ERROR", "message": "Database error"}),
            ),
        };
        (status, Json(body)).into_response()
    }
}

// ============================================================================
// Handlers
// ============================================================================

/// List all roles in a guild.
///
/// `GET /api/guilds/:guild_id/roles`
#[utoipa::path(
    get,
    path = "/api/guilds/{id}/roles",
    tag = "roles",
    params(("id" = Uuid, Path, description = "Guild ID")),
    responses((status = 200, body = Vec<RoleResponse>)),
    security(("bearer_auth" = []))
)]
#[tracing::instrument(skip(state))]
pub async fn list_roles(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(guild_id): Path<Uuid>,
) -> Result<Json<Vec<RoleResponse>>, RoleError> {
    // Just need to be a member to view roles
    let _ctx = require_guild_permission(&state.db, guild_id, auth.id, GuildPermissions::empty())
        .await
        .map_err(|e| match e {
            PermissionError::NotGuildMember => RoleError::NotMember,
            other => RoleError::Permission(other),
        })?;

    let roles = queries::list_roles(&state.db, guild_id).await?;

    let response: Vec<RoleResponse> = roles
        .into_iter()
        .map(
            |(id, guild_id, name, color, permissions, position, is_default, created_at)| {
                RoleResponse {
                    id,
                    guild_id,
                    name,
                    color,
                    permissions: permissions as u64,
                    position,
                    is_default,
                    created_at,
                }
            },
        )
        .collect();

    Ok(Json(response))
}

/// Create a new role.
///
/// `POST /api/guilds/:guild_id/roles`
#[utoipa::path(
    post,
    path = "/api/guilds/{id}/roles",
    tag = "roles",
    params(("id" = Uuid, Path, description = "Guild ID")),
    request_body = CreateRoleRequest,
    responses((status = 200, body = RoleResponse)),
    security(("bearer_auth" = []))
)]
#[tracing::instrument(skip(state, body))]
pub async fn create_role(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(guild_id): Path<Uuid>,
    Json(body): Json<CreateRoleRequest>,
) -> Result<Json<RoleResponse>, RoleError> {
    body.validate()
        .map_err(|e| RoleError::Validation(crate::validation::format_validation_errors(&e)))?;

    let ctx =
        require_guild_permission(&state.db, guild_id, auth.id, GuildPermissions::MANAGE_ROLES)
            .await
            .map_err(|e| match e {
                PermissionError::NotGuildMember => RoleError::NotMember,
                other => RoleError::Permission(other),
            })?;

    // Check if trying to grant permissions we don't have
    let new_perms = GuildPermissions::from_bits_truncate(body.permissions.unwrap_or(0));
    let actor_position = if ctx.is_owner {
        -1
    } else {
        ctx.highest_role_position.unwrap_or(i32::MAX)
    };
    can_manage_role(
        ctx.computed_permissions,
        actor_position,
        i32::MAX, // New role, no position yet
        Some(new_perms),
    )?;

    let mut tx = state.db.begin().await?;

    // Advisory lock seed 57 = role_create (see db/mod.rs registry)
    queries::lock_role_create(&mut tx, guild_id).await?;

    // Atomic count check inside lock
    let role_count = queries::count_roles_tx(&mut tx, guild_id).await?;

    if role_count >= state.config.max_roles_per_guild {
        return Err(RoleError::LimitExceeded(format!(
            "Maximum number of roles per guild reached ({})",
            state.config.max_roles_per_guild
        )));
    }

    // Get next position (higher number = lower rank)
    let max_position = queries::next_role_position(&mut tx, guild_id).await?;

    let role_id = Uuid::now_v7();
    let position = max_position + 1;

    let role = queries::insert_role(
        &mut tx,
        role_id,
        guild_id,
        &body.name,
        &body.color,
        new_perms.bits() as i64,
        position,
    )
    .await?;

    tx.commit().await?;

    Ok(Json(RoleResponse {
        id: role.0,
        guild_id: role.1,
        name: role.2,
        color: role.3,
        permissions: role.4 as u64,
        position: role.5,
        is_default: role.6,
        created_at: role.7,
    }))
}

/// Update a role.
///
/// `PATCH /api/guilds/:guild_id/roles/:role_id`
#[utoipa::path(
    patch,
    path = "/api/guilds/{id}/roles/{role_id}",
    tag = "roles",
    params(
        ("id" = Uuid, Path, description = "Guild ID"),
        ("role_id" = Uuid, Path, description = "Role ID")
    ),
    request_body = UpdateRoleRequest,
    responses((status = 200, body = RoleResponse)),
    security(("bearer_auth" = []))
)]
#[tracing::instrument(skip(state, body))]
pub async fn update_role(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((guild_id, role_id)): Path<(Uuid, Uuid)>,
    Json(body): Json<UpdateRoleRequest>,
) -> Result<Json<RoleResponse>, RoleError> {
    let ctx =
        require_guild_permission(&state.db, guild_id, auth.id, GuildPermissions::MANAGE_ROLES)
            .await
            .map_err(|e| match e {
                PermissionError::NotGuildMember => RoleError::NotMember,
                other => RoleError::Permission(other),
            })?;

    // Get current role
    let current_role = queries::fetch_role_state(&state.db, role_id, guild_id)
        .await?
        .ok_or(RoleError::NotFound)?;

    // Check hierarchy - cannot edit roles at or above our position
    let new_perms = body.permissions.map(GuildPermissions::from_bits_truncate);

    // Cannot edit @everyone role name
    if current_role.2 {
        if body.name.is_some() {
            return Err(RoleError::Validation(
                "Cannot rename @everyone role".to_string(),
            ));
        }

        // Cannot give @everyone dangerous permissions
        if let Some(perms) = new_perms {
            if !perms.validate_for_everyone() {
                return Err(RoleError::Validation(
                    "Cannot grant dangerous permissions to @everyone role".to_string(),
                ));
            }
        }
    }

    let actor_position = if ctx.is_owner {
        -1
    } else {
        ctx.highest_role_position.unwrap_or(i32::MAX)
    };
    can_manage_role(
        ctx.computed_permissions,
        actor_position,
        current_role.0,
        new_perms,
    )?;

    // Security: Prevent moving a role to a position above the actor's highest role
    // (lower number = higher rank, so new_position must be > actor's position)
    if let Some(new_position) = body.position {
        let actor_position = if ctx.is_owner {
            -1
        } else {
            ctx.highest_role_position.unwrap_or(i32::MAX)
        };
        if new_position <= actor_position {
            return Err(RoleError::Permission(PermissionError::RoleHierarchy {
                actor_position,
                target_position: new_position,
            }));
        }
    }

    let (role, bumped) = crate::ws::access::bump_after_if(
        body.permissions
            .is_some()
            .then_some(crate::ws::access::AccessChange::GuildRolesChanged { guild_id }),
        queries::update_role(
            &state.db,
            role_id,
            guild_id,
            &body.name,
            &body.color,
            body.permissions.map(|p| p as i64),
            body.position,
        ),
        |_| true,
    )
    .await?;
    if let Some(bumped) = bumped {
        crate::ws::access::access_changed(&state, bumped).await;
    }

    Ok(Json(RoleResponse {
        id: role.0,
        guild_id: role.1,
        name: role.2,
        color: role.3,
        permissions: role.4 as u64,
        position: role.5,
        is_default: role.6,
        created_at: role.7,
    }))
}

/// Delete a role.
///
/// `DELETE /api/guilds/:guild_id/roles/:role_id`
#[utoipa::path(
    delete,
    path = "/api/guilds/{id}/roles/{role_id}",
    tag = "roles",
    params(
        ("id" = Uuid, Path, description = "Guild ID"),
        ("role_id" = Uuid, Path, description = "Role ID")
    ),
    responses((status = 200, description = "Role deleted")),
    security(("bearer_auth" = []))
)]
#[tracing::instrument(skip(state))]
pub async fn delete_role(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((guild_id, role_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, RoleError> {
    let ctx =
        require_guild_permission(&state.db, guild_id, auth.id, GuildPermissions::MANAGE_ROLES)
            .await
            .map_err(|e| match e {
                PermissionError::NotGuildMember => RoleError::NotMember,
                other => RoleError::Permission(other),
            })?;

    // Get role to check position and if it's default
    let role = queries::fetch_role_position_and_default(&state.db, role_id, guild_id)
        .await?
        .ok_or(RoleError::NotFound)?;

    if role.1 {
        return Err(RoleError::Validation(
            "Cannot delete @everyone role".to_string(),
        ));
    }

    // Check hierarchy
    let actor_position = if ctx.is_owner {
        -1
    } else {
        ctx.highest_role_position.unwrap_or(i32::MAX)
    };
    can_manage_role(ctx.computed_permissions, actor_position, role.0, None)?;

    let ((), bumped) = crate::ws::access::bump_after(
        crate::ws::access::AccessChange::GuildRolesChanged { guild_id },
        queries::delete_role(&state.db, role_id),
    )
    .await?;
    crate::ws::access::access_changed(&state, bumped).await;

    Ok(Json(
        serde_json::json!({"deleted": true, "role_id": role_id}),
    ))
}

/// Assign a role to a member.
///
/// `POST /api/guilds/:guild_id/members/:user_id/roles/:role_id`
#[utoipa::path(
    post,
    path = "/api/guilds/{id}/members/{user_id}/roles/{role_id}",
    tag = "roles",
    params(
        ("id" = Uuid, Path, description = "Guild ID"),
        ("user_id" = Uuid, Path, description = "User ID"),
        ("role_id" = Uuid, Path, description = "Role ID")
    ),
    responses((status = 200, description = "Role assigned")),
    security(("bearer_auth" = []))
)]
#[tracing::instrument(skip(state))]
pub async fn assign_role(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((guild_id, user_id, role_id)): Path<(Uuid, Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, RoleError> {
    let ctx =
        require_guild_permission(&state.db, guild_id, auth.id, GuildPermissions::MANAGE_ROLES)
            .await
            .map_err(|e| match e {
                PermissionError::NotGuildMember => RoleError::NotMember,
                other => RoleError::Permission(other),
            })?;

    // Get role to check position and permissions
    let (position, permissions, is_default) =
        queries::fetch_role_state(&state.db, role_id, guild_id)
            .await?
            .ok_or(RoleError::NotFound)?;

    if is_default {
        return Err(RoleError::Validation(
            "Cannot assign @everyone role".to_string(),
        ));
    }

    // Check hierarchy, and that the actor has every permission of the role
    let actor_position = if ctx.is_owner {
        -1
    } else {
        ctx.highest_role_position.unwrap_or(i32::MAX)
    };
    let role_permissions = GuildPermissions::from_db(permissions);
    can_manage_role(
        ctx.computed_permissions,
        actor_position,
        position,
        Some(role_permissions),
    )?;

    // Check target is a member or a bot installed in the guild (a bot's
    // roles decide which channels it can see).
    if !queries::is_guild_member(&state.db, guild_id, user_id).await?
        && crate::permissions::bot_guild_context(&state.db, guild_id, user_id)
            .await?
            .is_none()
    {
        return Err(RoleError::Validation(
            "User is not a member of this guild".to_string(),
        ));
    }

    // Assign role (ignore if already assigned)
    // A role can also take access away (channel overrides that deny).
    let ((), bumped) = crate::ws::access::bump_after(
        crate::ws::access::AccessChange::MemberRolesChanged { guild_id, user_id },
        queries::assign_role_to_member(&state.db, guild_id, user_id, role_id, auth.id),
    )
    .await?;
    crate::ws::access::access_changed(&state, bumped).await;

    // Broadcast the member's new role set so clients update live.
    let role_ids = queries::member_role_ids(&state.db, guild_id, user_id).await?;
    if let Err(e) = crate::ws::broadcast_to_guild(
        &state.redis,
        guild_id,
        &crate::ws::ServerEvent::MemberRolesUpdated {
            guild_id,
            user_id,
            role_ids,
        },
    )
    .await
    {
        tracing::warn!("Failed to broadcast member_roles_updated (assign): {}", e);
    }

    Ok(Json(
        serde_json::json!({"assigned": true, "user_id": user_id, "role_id": role_id}),
    ))
}

/// Remove a role from a member.
///
/// `DELETE /api/guilds/:guild_id/members/:user_id/roles/:role_id`
#[utoipa::path(
    delete,
    path = "/api/guilds/{id}/members/{user_id}/roles/{role_id}",
    tag = "roles",
    params(
        ("id" = Uuid, Path, description = "Guild ID"),
        ("user_id" = Uuid, Path, description = "User ID"),
        ("role_id" = Uuid, Path, description = "Role ID")
    ),
    responses((status = 200, description = "Role removed")),
    security(("bearer_auth" = []))
)]
#[tracing::instrument(skip(state))]
pub async fn remove_role(
    State(state): State<AppState>,
    auth: AuthUser,
    Path((guild_id, user_id, role_id)): Path<(Uuid, Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, RoleError> {
    let ctx =
        require_guild_permission(&state.db, guild_id, auth.id, GuildPermissions::MANAGE_ROLES)
            .await
            .map_err(|e| match e {
                PermissionError::NotGuildMember => RoleError::NotMember,
                other => RoleError::Permission(other),
            })?;

    // Get role to check position
    let position = queries::fetch_role_position(&state.db, role_id, guild_id)
        .await?
        .ok_or(RoleError::NotFound)?;

    // Check hierarchy
    let actor_position = if ctx.is_owner {
        -1
    } else {
        ctx.highest_role_position.unwrap_or(i32::MAX)
    };
    can_manage_role(ctx.computed_permissions, actor_position, position, None)?;

    let (rows_affected, bumped) = crate::ws::access::bump_after_if(
        Some(crate::ws::access::AccessChange::MemberRolesChanged { guild_id, user_id }),
        queries::remove_role_from_member(&state.db, guild_id, user_id, role_id),
        |n| *n > 0,
    )
    .await?;

    if rows_affected == 0 {
        return Err(RoleError::NotFound);
    }
    if let Some(bumped) = bumped {
        crate::ws::access::access_changed(&state, bumped).await;
    }

    // Broadcast the member's new role set so clients update live.
    let role_ids = queries::member_role_ids(&state.db, guild_id, user_id).await?;
    if let Err(e) = crate::ws::broadcast_to_guild(
        &state.redis,
        guild_id,
        &crate::ws::ServerEvent::MemberRolesUpdated {
            guild_id,
            user_id,
            role_ids,
        },
    )
    .await
    {
        tracing::warn!("Failed to broadcast member_roles_updated (remove): {}", e);
    }

    Ok(Json(
        serde_json::json!({"removed": true, "user_id": user_id, "role_id": role_id}),
    ))
}
