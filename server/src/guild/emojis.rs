//! Guild Emojis API
//!
//! Handlers for managing custom guild emojis.

use axum::extract::{Multipart, Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use fred::interfaces::PubsubInterface;
use serde_json::json;
use uuid::Uuid;
use validator::Validate;

use super::queries::emojis as queries;
use crate::api::AppState;
use crate::auth::AuthUser;
use crate::guild::types::{CreateEmojiRequest, GuildEmoji, UpdateEmojiRequest};
use crate::ws::ServerEvent;

// ============================================================================
// Error Types
// ============================================================================

#[derive(Debug, thiserror::Error)]
pub enum EmojiError {
    #[error("Guild not found")]
    GuildNotFound,
    #[error("Emoji not found")]
    EmojiNotFound,
    #[error("Insufficient permissions")]
    Forbidden,
    #[error("Invalid filename")]
    InvalidFilename,
    #[error("File too large (maximum {max_size} bytes)")]
    FileTooLarge { max_size: usize },
    #[error("Invalid file type (must be PNG, JPEG, GIF, or WebP)")]
    InvalidFileType,
    #[error("No file provided")]
    NoFile,
    #[error("File storage not configured")]
    StorageNotConfigured,
    #[error("Storage error: {0}")]
    Storage(String),
    #[error("Validation error: {0}")]
    Validation(String),
    #[error("Limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("Database error: {0}")]
    Database(#[from] sqlx::Error),
}

impl IntoResponse for EmojiError {
    fn into_response(self) -> axum::response::Response {
        if let Self::FileTooLarge { max_size } = self {
            let message = format!(
                "File too large (max {} for emojis)",
                crate::util::format_file_size(max_size)
            );
            (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({
                    "error": "FILE_TOO_LARGE",
                    "message": message,
                    "max_size_bytes": max_size
                })),
            )
                .into_response()
        } else {
            let (status, code, message) = match &self {
                Self::GuildNotFound => {
                    (StatusCode::NOT_FOUND, "GUILD_NOT_FOUND", "Guild not found")
                }
                Self::EmojiNotFound => {
                    (StatusCode::NOT_FOUND, "EMOJI_NOT_FOUND", "Emoji not found")
                }
                Self::Forbidden => (
                    StatusCode::FORBIDDEN,
                    "FORBIDDEN",
                    "Insufficient permissions",
                ),
                Self::InvalidFilename => (
                    StatusCode::BAD_REQUEST,
                    "INVALID_FILENAME",
                    "Invalid filename",
                ),
                Self::InvalidFileType => (
                    StatusCode::UNSUPPORTED_MEDIA_TYPE,
                    "INVALID_FILE_TYPE",
                    "Invalid file type",
                ),
                Self::NoFile => (StatusCode::BAD_REQUEST, "NO_FILE", "No file provided"),
                Self::StorageNotConfigured => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "STORAGE_NOT_CONFIGURED",
                    "File storage not configured",
                ),
                Self::Storage(msg) => {
                    tracing::error!(error = %msg, "Emoji storage error");
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "STORAGE_ERROR",
                        "Storage operation failed",
                    )
                }
                Self::Validation(msg) => {
                    (StatusCode::BAD_REQUEST, "VALIDATION_ERROR", msg.as_str())
                }
                Self::LimitExceeded(msg) => (StatusCode::FORBIDDEN, "LIMIT_EXCEEDED", msg.as_str()),
                Self::Database(err) => {
                    tracing::error!("Database error: {}", err);
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "INTERNAL_ERROR",
                        "Database error",
                    )
                }
                Self::FileTooLarge { .. } => unreachable!("Handled above"),
            };
            (status, Json(json!({ "error": code, "message": message }))).into_response()
        }
    }
}

// ============================================================================
// Internal Helpers
// ============================================================================

async fn check_guild_membership(
    db: &sqlx::PgPool,
    guild_id: Uuid,
    user_id: Uuid,
) -> Result<bool, sqlx::Error> {
    queries::is_guild_member(db, guild_id, user_id).await
}

// ============================================================================
// Router
// ============================================================================

/// `max_upload_size` is the body limit of emoji creation (multipart).
pub fn router(max_upload_size: usize) -> Router<AppState> {
    Router::new()
        .route(
            "/",
            get(list_emojis)
                .post(create_emoji)
                .layer(axum::extract::DefaultBodyLimit::max(max_upload_size)),
        )
        .route(
            "/{emoji_id}",
            get(get_emoji).patch(update_emoji).delete(delete_emoji),
        )
}

/// Emoji pictures, without sign-in: an `<img>` cannot send a token. Like
/// avatars and server banners, a picture is open to whoever knows its
/// address; the list of a server's emojis is not.
pub fn public_router() -> Router<AppState> {
    Router::new().route(
        "/api/guilds/{id}/emojis/{emoji_id}/image",
        get(get_emoji_image),
    )
}

/// The picture formats an emoji can have: file extension and content type.
const PICTURE_FORMATS: [(&str, &str); 4] = [
    ("png", "image/png"),
    ("webp", "image/webp"),
    ("gif", "image/gif"),
    ("jpg", "image/jpeg"),
];

/// Where the picture of an emoji is stored.
fn picture_key(guild_id: Uuid, emoji_id: Uuid, extension: &str) -> String {
    format!("emojis/{guild_id}/{emoji_id}.{extension}")
}

// ============================================================================
// Handlers
// ============================================================================

/// List guild emojis.
///
/// `GET /api/guilds/{id}/emojis`
#[utoipa::path(
    get,
    path = "/api/guilds/{id}/emojis",
    tag = "emojis",
    params(("id" = Uuid, Path, description = "Guild ID")),
    responses((status = 200, body = Vec<GuildEmoji>)),
    security(("bearer_auth" = []))
)]
pub async fn list_emojis(
    State(state): State<AppState>,
    Path(guild_id): Path<Uuid>,
    auth_user: AuthUser,
) -> Result<Json<Vec<GuildEmoji>>, EmojiError> {
    // Check guild membership
    if !check_guild_membership(&state.db, guild_id, auth_user.id).await? {
        return Err(EmojiError::GuildNotFound);
    }

    let emojis = queries::list_guild_emojis(&state.db, guild_id).await?;

    Ok(Json(emojis))
}

/// Get specific emoji.
///
/// `GET /api/guilds/{id}/emojis/{emoji_id}`
#[utoipa::path(
    get,
    path = "/api/guilds/{id}/emojis/{emoji_id}",
    tag = "emojis",
    params(
        ("id" = Uuid, Path, description = "Guild ID"),
        ("emoji_id" = Uuid, Path, description = "Emoji ID")
    ),
    responses((status = 200, body = GuildEmoji)),
    security(("bearer_auth" = []))
)]
pub async fn get_emoji(
    State(state): State<AppState>,
    Path((guild_id, emoji_id)): Path<(Uuid, Uuid)>,
    auth_user: AuthUser,
) -> Result<Json<GuildEmoji>, EmojiError> {
    // Check guild membership
    if !check_guild_membership(&state.db, guild_id, auth_user.id).await? {
        return Err(EmojiError::GuildNotFound);
    }

    let emoji = queries::fetch_guild_emoji(&state.db, guild_id, emoji_id).await?;

    Ok(Json(emoji))
}

/// Create a custom emoji.
///
/// `POST /api/guilds/{id}/emojis`
/// Expects multipart form with `name` and `file`.
#[utoipa::path(
    post,
    path = "/api/guilds/{id}/emojis",
    tag = "emojis",
    params(("id" = Uuid, Path, description = "Guild ID")),
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses((status = 200, body = GuildEmoji)),
    security(("bearer_auth" = []))
)]
#[tracing::instrument(skip(state, auth_user, multipart))]
pub async fn create_emoji(
    State(state): State<AppState>,
    Path(guild_id): Path<Uuid>,
    auth_user: AuthUser,
    mut multipart: Multipart,
) -> Result<Json<GuildEmoji>, EmojiError> {
    if !check_guild_membership(&state.db, guild_id, auth_user.id).await? {
        return Err(EmojiError::GuildNotFound);
    }

    // Fast-path limit check: reject before parsing the multipart body or touching S3.
    // The definitive check (under advisory lock) happens again inside the transaction
    // to prevent races, but this early check avoids wasting bandwidth and avoids
    // returning a confusing Storage error when S3 is absent.
    let emoji_count = queries::count_guild_emojis(&state.db, guild_id).await?;
    if emoji_count >= state.config.max_emojis_per_guild {
        return Err(EmojiError::LimitExceeded(format!(
            "Maximum number of emojis per guild reached ({})",
            state.config.max_emojis_per_guild
        )));
    }

    let s3 = state.s3.as_ref().ok_or(EmojiError::StorageNotConfigured)?;

    let mut name: Option<String> = None;
    let mut file_data: Option<Vec<u8>> = None;

    // Parse multipart (outside lock — no DB interaction needed)
    while let Ok(Some(field)) = multipart.next_field().await {
        let field_name = field.name().unwrap_or_default().to_string();
        match field_name.as_str() {
            "name" => {
                let text = field
                    .text()
                    .await
                    .map_err(|e| EmojiError::Validation(e.to_string()))?;
                name = Some(text);
            }
            "file" => {
                let data = field
                    .bytes()
                    .await
                    .map_err(|e| EmojiError::Validation(e.to_string()))?;
                if data.len() > state.config.max_emoji_size {
                    return Err(EmojiError::FileTooLarge {
                        max_size: state.config.max_emoji_size,
                    });
                }
                file_data = Some(data.to_vec());
            }
            _ => {}
        }
    }

    let file_data = file_data.ok_or(EmojiError::NoFile)?;
    let name_str = name.ok_or(EmojiError::Validation("Name required".into()))?;

    // Validate request manually since we parsed multipart
    let req = CreateEmojiRequest {
        name: name_str.clone(),
    };
    if let Err(e) = req.validate() {
        return Err(EmojiError::Validation(
            crate::validation::format_validation_errors(&e),
        ));
    }

    // Validate actual file content using magic bytes (don't trust client-provided MIME type)
    let format = image::guess_format(&file_data)
        .map_err(|_| EmojiError::Validation("Unable to detect image format".to_string()))?;

    let (content_type, extension) = match format {
        image::ImageFormat::Png => ("image/png", "png"),
        image::ImageFormat::Jpeg => ("image/jpeg", "jpg"),
        image::ImageFormat::Gif => ("image/gif", "gif"),
        image::ImageFormat::WebP => ("image/webp", "webp"),
        _ => {
            return Err(EmojiError::Validation(
                "Unsupported image format. Only PNG, JPEG, GIF, and WebP are allowed.".to_string(),
            ))
        }
    };

    let animated = content_type == "image/gif";
    let emoji_id = Uuid::now_v7();

    let s3_key = picture_key(guild_id, emoji_id, extension);
    let image_url = format!("/api/guilds/{guild_id}/emojis/{emoji_id}/image");

    // Phase 1 — Reserve DB slot under advisory lock (short-lived).
    // Advisory lock seed 59 = emoji_create (see db/mod.rs registry).
    // Lock is held only for COUNT + INSERT, not during S3 upload.
    let mut tx = state.db.begin().await?;

    queries::lock_emoji_create(&mut tx, guild_id).await?;

    let emoji_count = queries::count_guild_emojis_tx(&mut tx, guild_id).await?;

    if emoji_count >= state.config.max_emojis_per_guild {
        return Err(EmojiError::LimitExceeded(format!(
            "Maximum number of emojis per guild reached ({})",
            state.config.max_emojis_per_guild
        )));
    }

    let emoji = queries::insert_guild_emoji(
        &mut tx,
        emoji_id,
        guild_id,
        &req.name,
        &image_url,
        animated,
        auth_user.id,
    )
    .await?;

    tx.commit().await?;

    // Phase 2 — Upload to S3 outside advisory lock — no longer blocks concurrent emoji creates.
    if let Err(upload_err) = s3.upload(&s3_key, file_data, content_type).await {
        // Compensation: delete the reserved DB row
        tracing::warn!(
            emoji_id = %emoji_id,
            guild_id = %guild_id,
            error = %upload_err,
            "S3 upload failed after DB insert, compensating by deleting emoji row"
        );

        if let Err(delete_err) = queries::delete_guild_emoji_compensation(&state.db, emoji_id).await
        {
            tracing::error!(
                emoji_id = %emoji_id,
                guild_id = %guild_id,
                error = %delete_err,
                "Failed to compensate: emoji DB row orphaned without S3 object"
            );
        }

        return Err(EmojiError::Storage(upload_err.to_string()));
    }

    // Re-query full list for broadcast
    let all_emojis = queries::list_guild_emojis(&state.db, guild_id).await?;

    let event = ServerEvent::GuildEmojiUpdated {
        guild_id,
        emojis: all_emojis,
    };

    // Manual broadcast using Redis
    let channel = crate::ws::channels::guild_events(guild_id);
    match serde_json::to_string(&event) {
        Ok(payload) => {
            if let Err(e) = state.redis.publish::<(), _, _>(channel, payload).await {
                tracing::error!(
                    error = %e,
                    guild_id = %guild_id,
                    event = "GuildEmojiUpdated",
                    "Failed to broadcast emoji creation via Redis - other clients will not receive real-time update"
                );
            }
        }
        Err(e) => {
            tracing::error!(
                error = %e,
                guild_id = %guild_id,
                "Failed to serialize GuildEmojiUpdated event - broadcast skipped"
            );
        }
    }

    Ok(Json(emoji))
}

/// The picture of an emoji (what `image_url` points to).
///
/// `GET /api/guilds/{id}/emojis/{emoji_id}/image`
#[utoipa::path(
    get,
    path = "/api/guilds/{id}/emojis/{emoji_id}/image",
    tag = "emojis",
    params(
        ("id" = Uuid, Path, description = "Guild ID"),
        ("emoji_id" = Uuid, Path, description = "Emoji ID")
    ),
    responses(
        (status = 200, description = "The picture"),
        (status = 404, description = "No such emoji"),
    ),
)]
#[tracing::instrument(skip(state))]
pub async fn get_emoji_image(
    State(state): State<AppState>,
    Path((guild_id, emoji_id)): Path<(Uuid, Uuid)>,
) -> Result<Response, EmojiError> {
    let emoji = queries::fetch_guild_emoji(&state.db, guild_id, emoji_id).await?;
    let s3 = state.s3.as_ref().ok_or(EmojiError::StorageNotConfigured)?;

    // The row does not say which format was uploaded, only whether it is a
    // GIF (`animated`).
    for (extension, content_type) in PICTURE_FORMATS {
        if emoji.animated != (extension == "gif") {
            continue;
        }
        let key = picture_key(guild_id, emoji_id, extension);
        let picture = s3
            .find_object_stream(&key)
            .await
            .map_err(|e| EmojiError::Storage(e.to_string()))?;
        if let Some(stream) = picture {
            let headers = [
                (header::CONTENT_TYPE, content_type),
                // An emoji's picture never changes; the day bounds how long
                // a deleted one stays in caches.
                (header::CACHE_CONTROL, "public, max-age=86400"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ];
            let body = axum::body::Body::new(stream.into_inner());
            return Ok((headers, body).into_response());
        }
    }
    Err(EmojiError::EmojiNotFound)
}

/// Update an emoji.
///
/// `PATCH /api/guilds/{id}/emojis/{emoji_id}`
#[utoipa::path(
    patch,
    path = "/api/guilds/{id}/emojis/{emoji_id}",
    tag = "emojis",
    params(
        ("id" = Uuid, Path, description = "Guild ID"),
        ("emoji_id" = Uuid, Path, description = "Emoji ID")
    ),
    request_body = UpdateEmojiRequest,
    responses((status = 200, body = GuildEmoji)),
    security(("bearer_auth" = []))
)]
pub async fn update_emoji(
    State(state): State<AppState>,
    Path((guild_id, emoji_id)): Path<(Uuid, Uuid)>,
    auth_user: AuthUser,
    Json(req): Json<UpdateEmojiRequest>,
) -> Result<Json<GuildEmoji>, EmojiError> {
    if let Err(e) = req.validate() {
        return Err(EmojiError::Validation(
            crate::validation::format_validation_errors(&e),
        ));
    }

    // Check ownership or MANAGE_GUILD permission
    let emoji = queries::fetch_guild_emoji(&state.db, guild_id, emoji_id).await?;

    if emoji.uploaded_by != Some(auth_user.id) {
        // Fallback: allow guild admins with MANAGE_GUILD permission
        crate::permissions::require_guild_permission(
            &state.db,
            guild_id,
            auth_user.id,
            crate::permissions::GuildPermissions::MANAGE_GUILD,
        )
        .await
        .map_err(|_| EmojiError::Forbidden)?;
    }

    let updated = queries::update_guild_emoji(&state.db, &req.name, emoji_id, guild_id).await?;

    // Broadcast update (full list)
    let all_emojis = queries::list_guild_emojis(&state.db, guild_id).await?;

    let event = ServerEvent::GuildEmojiUpdated {
        guild_id,
        emojis: all_emojis,
    };

    let channel = crate::ws::channels::guild_events(guild_id);
    match serde_json::to_string(&event) {
        Ok(payload) => {
            if let Err(e) = state.redis.publish::<(), _, _>(channel, payload).await {
                tracing::error!(
                    error = %e,
                    guild_id = %guild_id,
                    event = "GuildEmojiUpdated",
                    "Failed to broadcast emoji update via Redis - other clients will not receive real-time update"
                );
            }
        }
        Err(e) => {
            tracing::error!(
                error = %e,
                guild_id = %guild_id,
                "Failed to serialize GuildEmojiUpdated event - broadcast skipped"
            );
        }
    }

    Ok(Json(updated))
}

/// Delete an emoji.
///
/// `DELETE /api/guilds/{id}/emojis/{emoji_id}`
#[utoipa::path(
    delete,
    path = "/api/guilds/{id}/emojis/{emoji_id}",
    tag = "emojis",
    params(
        ("id" = Uuid, Path, description = "Guild ID"),
        ("emoji_id" = Uuid, Path, description = "Emoji ID")
    ),
    responses((status = 204, description = "Emoji deleted")),
    security(("bearer_auth" = []))
)]
pub async fn delete_emoji(
    State(state): State<AppState>,
    Path((guild_id, emoji_id)): Path<(Uuid, Uuid)>,
    auth_user: AuthUser,
) -> Result<StatusCode, EmojiError> {
    // Check existence and ownership or MANAGE_GUILD permission
    let emoji = queries::fetch_guild_emoji(&state.db, guild_id, emoji_id).await?;

    if emoji.uploaded_by != Some(auth_user.id) {
        crate::permissions::require_guild_permission(
            &state.db,
            guild_id,
            auth_user.id,
            crate::permissions::GuildPermissions::MANAGE_GUILD,
        )
        .await
        .map_err(|_| EmojiError::Forbidden)?;
    }

    // Delete from DB
    queries::delete_guild_emoji(&state.db, emoji_id).await?;

    // Delete from S3 (best effort)
    if let Some(s3) = &state.s3 {
        for (extension, _) in PICTURE_FORMATS {
            let key = picture_key(guild_id, emoji_id, extension);
            if let Err(e) = s3.delete(&key).await {
                tracing::warn!(
                    emoji_id = %emoji_id,
                    guild_id = %guild_id,
                    s3_key = %key,
                    error = %e,
                    "Failed to delete emoji file from S3"
                );
            }
        }
    }

    // Broadcast update (full list)
    let all_emojis = queries::list_guild_emojis(&state.db, guild_id).await?;

    let event = ServerEvent::GuildEmojiUpdated {
        guild_id,
        emojis: all_emojis,
    };

    let channel = crate::ws::channels::guild_events(guild_id);
    match serde_json::to_string(&event) {
        Ok(payload) => {
            if let Err(e) = state.redis.publish::<(), _, _>(channel, payload).await {
                tracing::error!(
                    error = %e,
                    guild_id = %guild_id,
                    event = "GuildEmojiUpdated",
                    "Failed to broadcast emoji deletion via Redis - other clients will not receive real-time update"
                );
            }
        }
        Err(e) => {
            tracing::error!(
                error = %e,
                guild_id = %guild_id,
                "Failed to serialize GuildEmojiUpdated event - broadcast skipped"
            );
        }
    }

    Ok(StatusCode::NO_CONTENT)
}
