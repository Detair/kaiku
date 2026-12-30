//! File Upload Handling
//!
//! Handles file uploads to S3-compatible storage and metadata management.

use axum::extract::{Multipart, Path, Query, State};
use axum::http::{HeaderName, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use uuid::Uuid;

use super::file_links::{self, Variant};
use super::s3::S3Client;
use super::types::{
    detect_mention_type, validate_message_content, AttachmentInfo, AttachmentResponse,
    AuthorProfile, DownloadQuery, MessageResponse, SignedUrlQuery, SignedUrlResponse, UploadedFile,
};
use super::ChatError;
use crate::api::AppState;
use crate::auth::jwt::validate_access_token;
use crate::auth::AuthUser;
use crate::db;

// ============================================================================
// Constants
// ============================================================================

/// Default allowed MIME types for uploads.
const DEFAULT_ALLOWED_TYPES: &[&str] = &[
    // Images
    "image/jpeg",
    "image/png",
    "image/gif",
    "image/webp",
    // Documents
    "application/pdf",
    "text/plain",
    // Audio
    "audio/mpeg",
    "audio/ogg",
    "audio/wav",
    // Video
    "video/mp4",
    "video/webm",
];

/// Validate file content against its claimed MIME type using magic byte detection.
///
/// Returns the verified MIME type (detected from content, or the claimed type for
/// formats where magic byte detection isn't possible like plain text).
fn validate_file_content(data: &[u8], claimed_mime: &str) -> Result<String, ChatError> {
    // For text/plain: infer can't detect plain text via magic bytes.
    // Accept if the content is valid UTF-8 and contains no null bytes (binary indicator).
    if claimed_mime == "text/plain" {
        if std::str::from_utf8(data).is_ok() && !data.contains(&0) {
            return Ok(claimed_mime.to_string());
        }
        return Err(ChatError::InvalidMimeType {
            mime_type: "binary data claimed as text/plain".to_string(),
        });
    }

    // Use magic byte detection for all other types
    let detected = if let Some(kind) = infer::get(data) {
        kind.mime_type().to_string()
    } else {
        // No magic bytes recognized — reject the file
        tracing::warn!(
            claimed_mime = %claimed_mime,
            size = data.len(),
            "File content does not match any known magic byte signature"
        );
        return Err(ChatError::InvalidMimeType {
            mime_type: format!("{claimed_mime} (content unrecognizable)"),
        });
    };

    // Allow if detected type matches claimed type
    if detected == claimed_mime {
        return Ok(detected);
    }

    // Allow known equivalent pairs (e.g. audio/ogg detected as video/ogg)
    let compatible = matches!(
        (claimed_mime, detected.as_str()),
        ("audio/ogg", "video/ogg") | ("audio/wav", "audio/x-wav")
    );

    if compatible {
        return Ok(claimed_mime.to_string());
    }

    tracing::warn!(
        claimed_mime = %claimed_mime,
        detected_mime = %detected,
        "File content type mismatch"
    );
    Err(ChatError::InvalidMimeType {
        mime_type: format!("{claimed_mime} (detected: {detected})"),
    })
}

/// Most attachments one message can carry.
pub const MAX_ATTACHMENTS_PER_MESSAGE: i64 = 10;

/// Number of attachments on `message_id`.
async fn attachment_count<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    message_id: Uuid,
) -> sqlx::Result<i64> {
    sqlx::query_scalar("SELECT COUNT(*) FROM file_attachments WHERE message_id = $1")
        .bind(message_id)
        .fetch_one(exec)
        .await
}

// ============================================================================
// Handlers
// ============================================================================

/// Upload a file attachment.
///
/// POST /api/messages/upload
///
/// Expects multipart form with:
/// - `file`: The file data
/// - `message_id`: UUID of the message to attach to
#[utoipa::path(
    post,
    path = "/api/messages/upload",
    tag = "uploads",
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses(
        (status = 201, body = UploadedFile),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state, auth_user, multipart))]
pub async fn upload_file(
    State(state): State<AppState>,
    auth_user: AuthUser,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<UploadedFile>), ChatError> {
    let mut file_data: Option<Vec<u8>> = None;
    let mut filename: Option<String> = None;
    let mut content_type: Option<String> = None;
    let mut message_id: Option<Uuid> = None;

    // Parse multipart form
    while let Ok(Some(field)) = multipart.next_field().await {
        let field_name = field.name().unwrap_or_default().to_string();

        match field_name.as_str() {
            "file" => {
                filename = field.file_name().map(String::from);
                content_type = field.content_type().map(String::from);

                let data = field
                    .bytes()
                    .await
                    .map_err(|e| ChatError::Validation(e.to_string()))?;

                // Check file size
                if data.len() > state.config.max_upload_size {
                    return Err(ChatError::FileTooLarge {
                        max_size: state.config.max_upload_size,
                    });
                }

                file_data = Some(data.to_vec());
            }
            "message_id" => {
                let text = field
                    .text()
                    .await
                    .map_err(|e| ChatError::Validation(e.to_string()))?;
                message_id = Some(
                    text.parse()
                        .map_err(|_| ChatError::Validation("Invalid message_id".to_string()))?,
                );
            }
            _ => {
                // Ignore unknown fields
            }
        }
    }

    // Validate required fields
    let file_data = file_data.ok_or(ChatError::NoFile)?;
    let filename = filename.ok_or(ChatError::InvalidFilename)?;
    let message_id =
        message_id.ok_or(ChatError::Validation("message_id is required".to_string()))?;

    // Sanitize filename
    let safe_filename = sanitize_filename(&filename);
    if safe_filename.is_empty() {
        return Err(ChatError::InvalidFilename);
    }

    // Determine content type
    let content_type = content_type
        .or_else(|| {
            mime_guess::from_path(&filename)
                .first()
                .map(|m| m.to_string())
        })
        .unwrap_or_else(|| "application/octet-stream".to_string());

    // Validate MIME type
    let allowed_types: Vec<&str> = state.config.allowed_mime_types.as_ref().map_or_else(
        || DEFAULT_ALLOWED_TYPES.to_vec(),
        |v| v.iter().map(std::string::String::as_str).collect(),
    );

    if !allowed_types.contains(&content_type.as_str()) {
        return Err(ChatError::InvalidMimeType {
            mime_type: content_type,
        });
    }

    // Validate actual file content matches claimed MIME type (magic byte check)
    let content_type = validate_file_content(&file_data, &content_type)?;

    // Verify message exists (and is not deleted)
    let message = db::find_message_by_id(&state.db, message_id)
        .await?
        .filter(|m| m.deleted_at.is_none())
        .ok_or(ChatError::MessageNotFound)?;

    // Only message author can attach files (anonymized messages cannot have files added)
    if message.user_id != Some(auth_user.id) {
        return Err(ChatError::Forbidden);
    }

    // Same rules as sending a message with a file, checked now (the author
    // may have lost access, `ATTACH_FILES` or been blocked since).
    super::send::authorize_send(
        &state,
        auth_user.id,
        message.channel_id,
        &super::send::SendIntent {
            content: "",
            encrypted: false,
            has_attachment: true,
        },
    )
    .await?;

    // Early refusal; re-checked under the message lock when storing.
    if attachment_count(&state.db, message_id).await? >= MAX_ATTACHMENTS_PER_MESSAGE {
        return Err(ChatError::TooManyAttachments {
            max: MAX_ATTACHMENTS_PER_MESSAGE,
        });
    }

    // Check S3 is configured
    let s3 = state.s3.as_ref().ok_or(ChatError::StorageNotConfigured)?;

    // Generate S3 key
    let file_id = Uuid::now_v7();
    let extension = std::path::Path::new(&safe_filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("bin");
    let s3_key = format!(
        "attachments/{}/{}/{}.{}",
        message.channel_id, message_id, file_id, extension
    );

    // Every object this upload may write is queued for deletion first; the
    // transaction that stores the attachment row takes the keys out again.
    // An error or a cancelled request in between leaves nothing behind.
    let mut pending = announce_upload(&state.db, s3, &s3_key).await?;

    // Process image before S3 upload (clones data internally for spawn_blocking)
    let file_size = file_data.len() as i64;
    let media = process_and_upload_variants(s3, &file_data, &content_type, &s3_key).await;

    // Upload original to S3
    if let Err(e) = s3.upload(&s3_key, file_data, &content_type).await {
        return Err(ChatError::Storage(e.to_string()));
    }
    crate::ws::test_hooks::after_object_upload(auth_user.id).await;

    // Save metadata to database: lock the message, re-check the cap.
    let stored = async {
        let mut tx = state.db.begin().await?;
        let live: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM messages
              WHERE id = $1 AND user_id = $2 AND deleted_at IS NULL FOR UPDATE",
        )
        .bind(message_id)
        .bind(auth_user.id)
        .fetch_optional(&mut *tx)
        .await?;
        if live.is_none() {
            return Err(ChatError::MessageNotFound);
        }
        if attachment_count(&mut *tx, message_id).await? >= MAX_ATTACHMENTS_PER_MESSAGE {
            return Err(ChatError::TooManyAttachments {
                max: MAX_ATTACHMENTS_PER_MESSAGE,
            });
        }
        let attachment = db::create_file_attachment(
            &mut *tx,
            message_id,
            &safe_filename,
            &content_type,
            file_size,
            &s3_key,
            media.width,
            media.height,
            media.blurhash.as_deref(),
            media.thumb_key.as_deref(),
            media.medium_key.as_deref(),
            media.processing_status,
        )
        .await?;
        pending
            .keep_in(&mut tx, stored_keys(&s3_key, &media))
            .await?;
        tx.commit().await?;
        Ok(attachment)
    }
    .await;
    // On an error the stored objects (original and variants) go with
    // `pending`.
    let attachment = stored.map_err(|e| {
        tracing::warn!(
            message_id = %message_id,
            "Attachment not stored, cleaning up S3 objects: {e}"
        );
        e
    })?;
    pending.kept();

    // Generate download URL
    let url = format!("/api/messages/attachments/{}", attachment.id);

    tracing::info!(
        attachment_id = %attachment.id,
        message_id = %message_id,
        filename = %safe_filename,
        size = file_size,
        "File uploaded successfully"
    );

    Ok((
        StatusCode::CREATED,
        Json(UploadedFile {
            id: attachment.id,
            filename: safe_filename,
            mime_type: content_type,
            size: file_size,
            url,
        }),
    ))
}

/// Upload a file and create a message in one request.
///
/// POST /`api/messages/channel/:channel_id/upload`
///
/// Expects multipart form with:
/// - `file`: The file data (required)
/// - `content`: Optional message text content
#[utoipa::path(
    post,
    path = "/api/messages/channel/{channel_id}/upload",
    tag = "uploads",
    params(("channel_id" = Uuid, Path, description = "Channel ID")),
    request_body(content = Vec<u8>, content_type = "multipart/form-data"),
    responses(
        (status = 201, body = MessageResponse),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state, auth_user, multipart))]
pub async fn upload_message_with_file(
    State(state): State<AppState>,
    auth_user: AuthUser,
    Path(channel_id): Path<Uuid>,
    mut multipart: Multipart,
) -> Result<(StatusCode, Json<MessageResponse>), ChatError> {
    let mut file_data: Option<Vec<u8>> = None;
    let mut filename: Option<String> = None;
    let mut content_type: Option<String> = None;
    let mut content: String = String::new();

    // Parse multipart form
    while let Ok(Some(field)) = multipart.next_field().await {
        let field_name = field.name().unwrap_or_default().to_string();

        match field_name.as_str() {
            "file" => {
                filename = field.file_name().map(String::from);
                content_type = field.content_type().map(String::from);

                let data = field
                    .bytes()
                    .await
                    .map_err(|e| ChatError::Validation(e.to_string()))?;

                // Check file size
                if data.len() > state.config.max_upload_size {
                    return Err(ChatError::FileTooLarge {
                        max_size: state.config.max_upload_size,
                    });
                }

                file_data = Some(data.to_vec());
            }
            "content" => {
                content = field
                    .text()
                    .await
                    .map_err(|e| ChatError::Validation(e.to_string()))?;
            }
            _ => {
                // Ignore unknown fields
            }
        }
    }

    // Validate required fields
    let file_data = file_data.ok_or(ChatError::NoFile)?;
    let filename = filename.ok_or(ChatError::InvalidFilename)?;

    // Sanitize filename
    let safe_filename = sanitize_filename(&filename);
    if safe_filename.is_empty() {
        return Err(ChatError::InvalidFilename);
    }

    // Determine content type
    let file_content_type = content_type
        .or_else(|| {
            mime_guess::from_path(&filename)
                .first()
                .map(|m| m.to_string())
        })
        .unwrap_or_else(|| "application/octet-stream".to_string());

    // Validate MIME type
    let allowed_types: Vec<&str> = state.config.allowed_mime_types.as_ref().map_or_else(
        || DEFAULT_ALLOWED_TYPES.to_vec(),
        |v| v.iter().map(std::string::String::as_str).collect(),
    );

    if !allowed_types.contains(&file_content_type.as_str()) {
        return Err(ChatError::InvalidMimeType {
            mime_type: file_content_type,
        });
    }

    // Validate actual file content matches claimed MIME type (magic byte check)
    let file_content_type = validate_file_content(&file_data, &file_content_type)?;

    // Validate message content length if provided
    // Note: Empty content is allowed when attaching files (file-only messages)
    if !content.is_empty() {
        validate_message_content(&content).map_err(|e| ChatError::Validation(e.to_string()))?;
    }

    // Same send rules as text messages (access, permissions, blocks, mentions,
    // content filter), checked before anything is stored.
    let channel = super::send::authorize_send(
        &state,
        auth_user.id,
        channel_id,
        &super::send::SendIntent {
            content: &content,
            encrypted: false,
            has_attachment: true,
        },
    )
    .await?;

    // Check S3 is configured
    let s3 = state.s3.as_ref().ok_or(ChatError::StorageNotConfigured)?;

    // The message ID is fixed up front so the storage key can carry it; the
    // message row is only written once the objects are stored.
    let message_id = Uuid::now_v7();
    let file_id = Uuid::now_v7();
    let extension = std::path::Path::new(&safe_filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("bin");
    let s3_key = format!("attachments/{channel_id}/{message_id}/{file_id}.{extension}");

    // Every object this upload may write is queued for deletion first; the
    // transaction that stores the message and its attachment takes the keys
    // out again. An error or a cancelled request in between leaves nothing
    // behind.
    let mut pending = announce_upload(&state.db, s3, &s3_key).await?;

    // Process image before S3 upload (clones data internally for spawn_blocking)
    let file_size = file_data.len() as i64;
    let media = process_and_upload_variants(s3, &file_data, &file_content_type, &s3_key).await;

    // Upload original to S3. On failure nothing has been written to the
    // database, and the objects written so far go with `pending`.
    if let Err(e) = s3.upload(&s3_key, file_data, &file_content_type).await {
        tracing::error!(
            message_id = %message_id,
            error = %e,
            "S3 upload failed; no message created"
        );
        return Err(ChatError::Storage(e.to_string()));
    }
    crate::ws::test_hooks::after_object_upload(auth_user.id).await;

    // Insert message and attachment in one transaction
    let stored = async {
        let mut tx = state.db.begin().await?;
        let message =
            db::create_message_with_id(&mut *tx, message_id, channel_id, auth_user.id, &content)
                .await?;
        let attachment = db::create_file_attachment(
            &mut *tx,
            message.id,
            &safe_filename,
            &file_content_type,
            file_size,
            &s3_key,
            media.width,
            media.height,
            media.blurhash.as_deref(),
            media.thumb_key.as_deref(),
            media.medium_key.as_deref(),
            media.processing_status,
        )
        .await?;
        pending
            .keep_in(&mut tx, stored_keys(&s3_key, &media))
            .await?;
        tx.commit().await?;
        Ok::<_, sqlx::Error>((message, attachment))
    }
    .await;

    let (message, attachment) = match stored {
        Ok(v) => {
            pending.kept();
            v
        }
        Err(e) => {
            // The stored objects go with `pending`.
            tracing::error!(
                message_id = %message_id,
                error = %e,
                "Failed to store message with attachment"
            );
            return Err(e.into());
        }
    };

    // Get author profile for response. The message is already committed, so a
    // lookup failure falls back to a placeholder instead of failing the request
    // (which would skip the dispatch below).
    let author_user = match db::find_user_by_id(&state.db, auth_user.id).await {
        Ok(user) => user,
        Err(e) => {
            tracing::warn!(
                message_id = %message.id,
                error = %e,
                "Author lookup failed after upload commit; using placeholder profile"
            );
            None
        }
    };
    let author = author_user
        .map(AuthorProfile::from)
        .unwrap_or_else(|| AuthorProfile {
            id: auth_user.id,
            username: "unknown".to_string(),
            display_name: "Unknown User".to_string(),
            avatar_url: None,
            status: "offline".to_string(),
            is_system: false,
        });

    let mention_type = detect_mention_type(&message.content, Some(&author.username));

    let mut response = MessageResponse {
        id: message.id,
        channel_id: message.channel_id,
        author: author.clone(),
        content: message.content.clone(),
        encrypted: message.encrypted,
        attachments: vec![AttachmentInfo::from_db(&attachment)],
        reply_to: message.reply_to,
        parent_id: message.parent_id,
        thread_reply_count: message.thread_reply_count,
        thread_last_reply_at: message.thread_last_reply_at,
        thread_info: None,
        edited_at: message.edited_at,
        created_at: message.created_at,
        mention_type,
        reactions: None,
        pinned: false,
        message_type: message.message_type,
        nonce: None,
        embeds: message
            .embeds
            .as_ref()
            .and_then(|v| serde_json::from_value(v.clone()).ok()),
        components: message
            .components
            .as_ref()
            .and_then(|v| serde_json::from_value(v.clone()).ok()),
        webhook_id: None,
        security_notice: None,
    };

    // Broadcast payload excludes the nonce — it's only for the sender
    let message_json = serde_json::to_value(&response).unwrap_or_default();

    // Set nonce for the HTTP response to the sender
    response.nonce = message.nonce;

    super::send::dispatch_new_message(
        &state,
        super::send::NewMessageDispatch {
            channel: &channel,
            author_id: auth_user.id,
            message_id: message.id,
            content: &message.content,
            encrypted: false,
            is_crosspost: message.is_crosspost,
            message_json,
        },
    )
    .await;

    tracing::info!(
        message_id = %message.id,
        attachment_id = %attachment.id,
        filename = %safe_filename,
        size = file_size,
        "Message with file uploaded successfully"
    );

    Ok((StatusCode::CREATED, Json(response)))
}

/// Get attachment metadata.
///
/// GET /api/messages/attachments/:id
#[utoipa::path(
    get,
    path = "/api/messages/attachments/{id}",
    tag = "messages",
    params(("id" = Uuid, Path, description = "Attachment ID")),
    responses(
        (status = 200, description = "Attachment file"),
    ),
    security(("bearer_auth" = [])),
)]
pub async fn get_attachment(
    State(state): State<AppState>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
) -> Result<Json<AttachmentResponse>, ChatError> {
    authorize_attachment_read(&state, auth_user.id, id).await?;

    let attachment = db::find_file_attachment_by_id(&state.db, id)
        .await?
        .ok_or(ChatError::FileNotFound)?;

    Ok(Json(attachment.into()))
}

/// A deprecated `?token=` taken off a download URI (see
/// [`strip_download_secrets`]). Never logged.
#[derive(Clone)]
pub struct QueryToken(String);

/// The `sig` of a signed link taken off a download URI (see
/// [`strip_download_secrets`]). Never logged.
#[derive(Clone)]
pub struct LinkSignature(String);

impl std::fmt::Debug for QueryToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("QueryToken([REDACTED])")
    }
}

impl std::fmt::Debug for LinkSignature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LinkSignature([REDACTED])")
    }
}

/// Outermost middleware: on attachment download URIs, remove the query
/// parameters that give access (`sig` of a signed link, the deprecated
/// `token`) and hand them to the handler as [`LinkSignature`] and
/// [`QueryToken`] extensions, so request spans, access logs and metrics
/// never see them.
pub async fn strip_download_secrets(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let path = request.uri().path();
    let is_download = path.starts_with("/api/messages/attachments/") && path.ends_with("/download");
    if is_download {
        if let Some(query) = request.uri().query() {
            let pairs: Vec<(String, String)> =
                serde_urlencoded::from_str(query).unwrap_or_default();
            if pairs.iter().any(|(k, _)| k == "token" || k == "sig") {
                let mut token = None;
                let mut signature = None;
                let mut kept = Vec::with_capacity(pairs.len());
                for (k, v) in pairs {
                    match k.as_str() {
                        "token" => {
                            token.get_or_insert(v);
                        }
                        "sig" => {
                            signature.get_or_insert(v);
                        }
                        _ => kept.push((k, v)),
                    }
                }
                let rest = serde_urlencoded::to_string(&kept).unwrap_or_default();
                let path_and_query = if rest.is_empty() {
                    path.to_string()
                } else {
                    format!("{path}?{rest}")
                };
                let mut parts = request.uri().clone().into_parts();
                parts.path_and_query = path_and_query.parse().ok();
                match axum::http::Uri::from_parts(parts) {
                    Ok(uri) => *request.uri_mut() = uri,
                    // Never pass a secret on in the URI.
                    Err(_) => return ChatError::Forbidden.into_response(),
                }
                if let Some(token) = token {
                    request.extensions_mut().insert(QueryToken(token));
                }
                if let Some(signature) = signature {
                    request.extensions_mut().insert(LinkSignature(signature));
                }
            }
        }
    }
    next.run(request).await
}

/// Set once the deprecated `?token=` was seen by this process.
static QUERY_TOKEN_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Download a file (stream from S3).
///
/// GET /api/messages/attachments/:id/download
///
/// Supports three ways to prove access:
/// 1. Authorization header (Bearer token) - standard API auth
/// 2. `exp` and `sig` query parameters - a link from the `/url` endpoint, good for this one file
///    until it expires
/// 3. `token` query parameter - **deprecated**, kept for one more release for old clients; use the
///    header or a link from the `/url` endpoint
#[utoipa::path(
    get,
    path = "/api/messages/attachments/{id}/download",
    tag = "messages",
    params(
        ("id" = Uuid, Path, description = "Attachment ID"),
        ("variant" = Option<String>, Query, description = "Variant: 'thumbnail' or 'medium'"),
        ("exp" = Option<i64>, Query,
            description = "Expiry (Unix seconds) of a link from \
                           `/api/messages/attachments/{id}/url`"),
        ("sig" = Option<String>, Query, description = "Signature of such a link"),
        ("token" = Option<String>, Query, deprecated,
            description = "Deprecated: access token in the URL. Send `Authorization: Bearer` \
                           instead, or use `/api/messages/attachments/{id}/url`. Removed in a \
                           later release."),
    ),
    responses(
        (status = 200, description = "File download"),
    ),
    security((), ("bearer_auth" = [])),
)]
pub async fn download(
    State(state): State<AppState>,
    auth_user: Option<AuthUser>,
    link_signature: Option<axum::Extension<LinkSignature>>,
    query_token: Option<axum::Extension<QueryToken>>,
    Path(id): Path<Uuid>,
    Query(query): Query<DownloadQuery>,
) -> Result<Response, ChatError> {
    let variant = parse_variant(query.variant.as_deref())?;

    // Who asks: a user (header or deprecated token), or nobody in particular
    // with a link this server signed for exactly this file.
    let user_id = if let Some(user) = auth_user {
        Some(user.id)
    } else if let Some(axum::Extension(LinkSignature(signature))) = link_signature {
        let key = state.config.auth_hmac_key.as_bytes();
        let now = chrono::Utc::now().timestamp();
        let valid = query
            .exp
            .is_some_and(|exp| file_links::verify(key, id, variant, exp, &signature, now));
        if !valid {
            return Err(ChatError::Forbidden);
        }
        None
    } else if let Some(axum::Extension(QueryToken(token))) = query_token {
        if !QUERY_TOKEN_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!(
                "Deprecated: an attachment download authenticated with ?token= (logged once \
                 per process). Clients should send an Authorization header instead."
            );
        }
        // Validate token from query parameter
        let claims = validate_access_token(&token, &state.config.jwt_public_key)
            .map_err(|_| ChatError::Forbidden)?;
        // This path bypasses `require_auth`, so apply its rules here: the
        // committed session row decides (B.4 rev 5), then the ban and a
        // pending forced password change.
        let session = match crate::auth::session_check::check_claims(
            &state.db,
            &state.redis,
            &claims.sub,
            claims.sid.as_deref(),
        )
        .await
        {
            Ok(s) => s,
            Err(crate::auth::session_check::Refusal::Invalid) => {
                return Err(ChatError::SessionEnded)
            }
            Err(crate::auth::session_check::Refusal::Banned) => return Err(ChatError::Forbidden),
            Err(crate::auth::session_check::Refusal::Db(e)) => return Err(e.into()),
        };
        if session.user.must_change_password {
            return Err(ChatError::PasswordChangeRequired);
        }
        Some(session.user.id)
    } else {
        return Err(ChatError::Forbidden);
    };

    // Check S3 is configured (after the caller checks, so a pending user gets
    // PASSWORD_CHANGE_REQUIRED even without storage).
    let s3 = state.s3.as_ref().ok_or(ChatError::StorageNotConfigured)?;

    match user_id {
        Some(user_id) => authorize_attachment_read(&state, user_id, id).await?,
        // The link was signed for somebody with access. A file whose message
        // was deleted since is not served any more.
        None => {
            db::find_attachment_channel(&state.db, id)
                .await?
                .ok_or(ChatError::Forbidden)?;
        }
    }

    // Get attachment metadata
    let attachment = db::find_file_attachment_by_id(&state.db, id)
        .await?
        .ok_or(ChatError::FileNotFound)?;

    let (s3_key, content_type) = stored_object(&attachment, variant);
    let content_type = content_type.to_string();

    // Fetch from S3
    let stream = s3
        .get_object_stream(s3_key)
        .await
        .map_err(|e| ChatError::Storage(e.to_string()))?;

    // Create stream body
    // ByteStream can be converted directly to Axum Body via into_inner()
    let sdk_body = stream.into_inner();
    let body = axum::body::Body::new(sdk_body);

    // Adjust filename extension when serving a WebP variant
    let display_filename = if content_type == "image/webp" && content_type != attachment.mime_type {
        let stem = attachment
            .filename
            .rsplit_once('.')
            .map_or(attachment.filename.as_str(), |(stem, _)| stem);
        format!("{stem}.webp")
    } else {
        attachment.filename.clone()
    };

    // Set headers
    let disposition = if content_type.starts_with("image/")
        || content_type.starts_with("video/")
        || content_type.starts_with("audio/")
    {
        "inline"
    } else {
        "attachment"
    };
    let headers = [
        (axum::http::header::CONTENT_TYPE, content_type.clone()),
        (
            axum::http::header::CONTENT_DISPOSITION,
            content_disposition(disposition, &display_filename),
        ),
        (
            axum::http::header::CACHE_CONTROL,
            // Only the viewer's own cache, and at most an hour: a deleted
            // file or lost access is not served from cache for long.
            "private, max-age=3600".to_string(),
        ),
        (
            HeaderName::from_static("x-content-type-options"),
            "nosniff".to_string(),
        ),
        (
            // A file opened on its own runs no script and gets an origin of
            // its own, whatever types the operator allows.
            axum::http::header::CONTENT_SECURITY_POLICY,
            "sandbox".to_string(),
        ),
    ];

    Ok((headers, body).into_response())
}

/// Get a short-lived download link for an attachment.
///
/// GET /api/messages/attachments/:id/url
///
/// The link can be used directly as `<img src>` or for downloads, without the
/// access token in it. Where viewers can reach the object storage it is a
/// presigned storage URL, otherwise a signed link of this server
/// ([`file_links`]) at its public address. Always a complete address: the
/// desktop app's page is not served from here.
#[utoipa::path(
    get,
    path = "/api/messages/attachments/{id}/url",
    tag = "messages",
    params(
        ("id" = Uuid, Path, description = "Attachment ID"),
        ("variant" = Option<String>, Query, description = "Variant: 'thumbnail' or 'medium'"),
    ),
    responses(
        (status = 200, body = SignedUrlResponse, description = "Short-lived download link"),
        (status = 403, description = "Access denied"),
        (status = 404, description = "Attachment not found"),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state), fields(user_id = %auth_user.id))]
pub async fn get_signed_url(
    State(state): State<AppState>,
    auth_user: AuthUser,
    Path(id): Path<Uuid>,
    Query(query): Query<SignedUrlQuery>,
) -> Result<Json<SignedUrlResponse>, ChatError> {
    let s3 = state.s3.as_ref().ok_or(ChatError::StorageNotConfigured)?;

    authorize_attachment_read(&state, auth_user.id, id).await?;

    // Get attachment metadata
    let attachment = db::find_file_attachment_by_id(&state.db, id)
        .await?
        .ok_or(ChatError::FileNotFound)?;
    let variant = parse_variant(query.variant.as_deref())?;
    let expires_in = state.config.s3_presign_expiry;

    let url = if state.config.storage_is_public() {
        let (s3_key, _) = stored_object(&attachment, variant);
        s3.presign_get(s3_key).await.map_err(|e| {
            tracing::error!(
                attachment_id = %id,
                s3_key = %s3_key,
                "Failed to generate presigned URL: {e}"
            );
            ChatError::Storage(e.to_string())
        })?
    } else {
        let expires_at = chrono::Utc::now().timestamp().saturating_add(expires_in);
        let path = file_links::signed_path(
            state.config.auth_hmac_key.as_bytes(),
            id,
            variant,
            expires_at,
        );
        format!("{}{path}", state.config.public_origin.origin)
    };

    Ok(Json(SignedUrlResponse { url, expires_in }))
}

// ============================================================================
// Helpers
// ============================================================================

/// The `variant` query parameter, or the validation error for anything else.
fn parse_variant(raw: Option<&str>) -> Result<Variant, ChatError> {
    Variant::parse(raw).ok_or_else(|| {
        ChatError::Validation(format!(
            "Invalid variant '{}'. Supported values are 'thumbnail' and 'medium'",
            raw.unwrap_or_default()
        ))
    })
}

/// Storage key and content type of `variant`; the original when the variant
/// was never made.
fn stored_object(attachment: &db::FileAttachment, variant: Variant) -> (&str, &str) {
    let made = match variant {
        Variant::Original => None,
        Variant::Thumbnail => attachment.thumbnail_s3_key.as_deref(),
        Variant::Medium => attachment.medium_s3_key.as_deref(),
    };
    made.map_or((&attachment.s3_key, &attachment.mime_type), |key| {
        (key, "image/webp")
    })
}

/// Check that `user_id` may read attachment `attachment_id`.
///
/// The attachment's message must not be deleted, and the user needs the same
/// access as for reading that message's channel (`VIEW_CHANNEL` with
/// overrides in a guild, participation in a DM or group DM). An unknown
/// attachment answers like a refused one (403), so ids cannot be probed.
async fn authorize_attachment_read(
    state: &AppState,
    user_id: Uuid,
    attachment_id: Uuid,
) -> Result<(), ChatError> {
    let channel_id = db::find_attachment_channel(&state.db, attachment_id)
        .await?
        .ok_or(ChatError::Forbidden)?;
    crate::permissions::require_channel_access(&state.db, user_id, channel_id)
        .await
        .map_err(|e| match e {
            crate::permissions::PermissionError::DatabaseError(msg) => {
                tracing::error!(error = %msg, "Attachment access check failed");
                ChatError::Database(sqlx::Error::Protocol(msg))
            }
            _ => ChatError::Forbidden,
        })?;
    Ok(())
}

/// Output of image processing + variant S3 upload pipeline.
struct MediaProcessingOutput {
    width: Option<i32>,
    height: Option<i32>,
    blurhash: Option<String>,
    thumb_key: Option<String>,
    medium_key: Option<String>,
    processing_status: &'static str,
}

/// Process an image and upload thumbnail/medium variants to S3.
///
/// Returns metadata for storing in the database. Processing failures are
/// logged and result in `processing_status = "failed"` — they never propagate
/// as errors to avoid blocking the upload.
async fn process_and_upload_variants(
    s3: &S3Client,
    file_data: &[u8],
    content_type: &str,
    base_s3_key: &str,
) -> MediaProcessingOutput {
    if !content_type.starts_with("image/") {
        return MediaProcessingOutput {
            width: None,
            height: None,
            blurhash: None,
            thumb_key: None,
            medium_key: None,
            processing_status: "skipped",
        };
    }

    // process_image takes &[u8] but spawn_blocking needs 'static
    let data = file_data.to_vec();
    let mime = content_type.to_string();
    let meta = match tokio::task::spawn_blocking(move || {
        super::media_processing::process_image(&data, &mime)
    })
    .await
    {
        Ok(Ok(result)) => result,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "Image processing failed, storing without variants");
            return MediaProcessingOutput {
                width: None,
                height: None,
                blurhash: None,
                thumb_key: None,
                medium_key: None,
                processing_status: "failed",
            };
        }
        Err(e) => {
            tracing::warn!(error = %e, "Image processing task panicked");
            return MediaProcessingOutput {
                width: None,
                height: None,
                blurhash: None,
                thumb_key: None,
                medium_key: None,
                processing_status: "failed",
            };
        }
    };

    // Upload variants to S3
    let [thumb_object, medium_object] = variant_keys(base_s3_key);

    let thumb_key = if let Some(ref thumb) = meta.thumbnail {
        let key = thumb_object;
        if let Err(e) = s3
            .upload(&key, thumb.data.clone(), &thumb.content_type)
            .await
        {
            tracing::warn!(error = %e, "Failed to upload thumbnail variant");
            None
        } else {
            tracing::debug!(
                width = thumb.width,
                height = thumb.height,
                "Uploaded thumbnail variant"
            );
            Some(key)
        }
    } else {
        None
    };

    let medium_key = if let Some(ref medium) = meta.medium {
        let key = medium_object;
        if let Err(e) = s3
            .upload(&key, medium.data.clone(), &medium.content_type)
            .await
        {
            tracing::warn!(error = %e, "Failed to upload medium variant");
            None
        } else {
            tracing::debug!(
                width = medium.width,
                height = medium.height,
                "Uploaded medium variant"
            );
            Some(key)
        }
    } else {
        None
    };

    // Determine processing status: "processed" if all expected variants uploaded,
    // "partial" if some variant uploads failed
    let expected_thumb = meta.thumbnail.is_some();
    let expected_medium = meta.medium.is_some();
    let all_uploaded =
        (!expected_thumb || thumb_key.is_some()) && (!expected_medium || medium_key.is_some());
    let processing_status = if all_uploaded { "processed" } else { "partial" };

    MediaProcessingOutput {
        width: Some(meta.width.min(i32::MAX as u32) as i32),
        height: Some(meta.height.min(i32::MAX as u32) as i32),
        blurhash: Some(meta.blurhash),
        thumb_key,
        medium_key,
        processing_status,
    }
}

/// The keys of the thumbnail and medium variants of the object `base_s3_key`.
fn variant_keys(base_s3_key: &str) -> [String; 2] {
    let base_key = base_s3_key
        .rsplit_once('.')
        .map_or(base_s3_key, |(base, _)| base);
    [
        format!("{base_key}_thumb.webp"),
        format!("{base_key}_medium.webp"),
    ]
}

/// The keys an attachment row references: the original and the variants
/// that were stored.
fn stored_keys(s3_key: &str, media: &MediaProcessingOutput) -> Vec<String> {
    std::iter::once(s3_key.to_string())
        .chain(media.thumb_key.clone())
        .chain(media.medium_key.clone())
        .collect()
}

/// Queue the original and both possible variants of an upload for deletion
/// before any of them is written (see [`UploadKeys`]).
///
/// [`UploadKeys`]: super::storage_cleanup::UploadKeys
async fn announce_upload(
    pool: &sqlx::PgPool,
    s3: &S3Client,
    s3_key: &str,
) -> sqlx::Result<super::storage_cleanup::UploadKeys<S3Client>> {
    let [thumb, medium] = variant_keys(s3_key);
    super::storage_cleanup::UploadKeys::announce(pool, s3, vec![s3_key.to_string(), thumb, medium])
        .await
}

/// `Content-Disposition` for a download. Header values are ASCII only, so a
/// name with other letters is sent percent-encoded (`filename*`, RFC 6266),
/// next to a plain fallback.
fn content_disposition(disposition: &str, filename: &str) -> String {
    use std::fmt::Write as _;

    let plain: String = filename
        .chars()
        .map(|c| match c {
            '"' | '\\' => '_',
            ' '..='~' => c,
            _ => '_',
        })
        .collect();
    let mut value = format!("{disposition}; filename=\"{plain}\"");
    if plain != filename {
        value.push_str("; filename*=UTF-8''");
        for b in filename.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_') {
                value.push(char::from(b));
            } else {
                let _ = write!(value, "%{b:02X}");
            }
        }
    }
    value
}

/// Sanitize a filename to prevent path traversal and other issues.
fn sanitize_filename(filename: &str) -> String {
    // Extract just the filename part (no directory components)
    let name = std::path::Path::new(filename)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");

    // Remove dangerous characters, keep alphanumeric, dots, dashes, underscores
    name.chars()
        .filter(|c| c.is_alphanumeric() || *c == '.' || *c == '-' || *c == '_')
        .take(255)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_disposition_is_a_valid_header_for_any_name() {
        assert_eq!(
            content_disposition("inline", "cat.jpg"),
            "inline; filename=\"cat.jpg\""
        );
        assert_eq!(
            content_disposition("attachment", "Müller_写真.pdf"),
            "attachment; filename=\"M_ller___.pdf\"; \
             filename*=UTF-8''M%C3%BCller_%E5%86%99%E7%9C%9F.pdf"
        );
        for name in ["Müller.pdf", "a\"b\\c.txt", "x\r\ny", ""] {
            let value = content_disposition("inline", name);
            assert!(axum::http::HeaderValue::from_str(&value).is_ok(), "{value}");
        }
    }

    #[test]
    fn test_sanitize_filename() {
        assert_eq!(sanitize_filename("test.png"), "test.png");
        assert_eq!(sanitize_filename("../../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("file-name_123.jpg"), "file-name_123.jpg");
        assert_eq!(sanitize_filename(""), "");
        assert_eq!(sanitize_filename("test<script>.png"), "testscript.png");
    }

    #[test]
    fn test_sanitize_removes_spaces() {
        // Spaces are removed (not in allowed chars)
        assert_eq!(
            sanitize_filename("file with spaces.jpg"),
            "filewithspaces.jpg"
        );
    }

    #[test]
    fn test_sanitize_truncates_long_names() {
        let long_name = "a".repeat(300) + ".txt";
        let result = sanitize_filename(&long_name);
        assert!(result.len() <= 255);
    }
}
