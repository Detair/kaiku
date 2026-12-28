//! E2EE Key Management
//!
//! Handles device identity keys, one-time prekeys, and key backups
//! for end-to-end encrypted messaging using the Olm/Megolm protocol.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

use crate::api::AppState;
use crate::auth::{AuthError, AuthUser};

// ============================================================================
// Request/Response Types
// ============================================================================

/// Request to upload device keys.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct UploadKeysRequest {
    /// Optional human-readable device name (e.g., "Desktop", "Phone").
    pub device_name: Option<String>,
    /// Ed25519 signing key (base64-encoded public key).
    pub identity_key_ed25519: String,
    /// Curve25519 key exchange key (base64-encoded public key).
    pub identity_key_curve25519: String,
    /// One-time prekeys to upload.
    pub one_time_prekeys: Vec<PrekeyUpload>,
}

/// A single prekey to upload.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct PrekeyUpload {
    /// Unique identifier for this prekey (usually a counter or UUID).
    pub key_id: String,
    /// Curve25519 public key (base64-encoded).
    pub public_key: String,
}

/// Response after uploading keys.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct UploadKeysResponse {
    /// The device ID (new or existing).
    pub device_id: Uuid,
    /// Number of prekeys that were actually uploaded (excludes duplicates).
    pub prekeys_uploaded: usize,
    /// Number of prekeys that were skipped due to validation errors.
    pub prekeys_skipped: usize,
}

/// Response containing a user's device keys.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct UserKeysResponse {
    /// List of devices with their public keys.
    pub devices: Vec<DeviceKeys>,
}

/// Request to claim a prekey from a specific device.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct ClaimPrekeyRequest {
    /// The device ID to claim a prekey from.
    pub device_id: Uuid,
}

/// Response after claiming a prekey.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ClaimPrekeyResponse {
    /// The device ID the prekey was claimed from.
    pub device_id: Uuid,
    /// Ed25519 signing key (base64-encoded).
    pub identity_key_ed25519: String,
    /// Curve25519 key exchange key (base64-encoded).
    pub identity_key_curve25519: String,
    /// The claimed one-time prekey (if available).
    pub one_time_prekey: Option<ClaimedPrekey>,
}

/// A claimed one-time prekey.
#[derive(Debug, Serialize, FromRow, utoipa::ToSchema)]
pub struct ClaimedPrekey {
    /// Unique identifier for this prekey.
    pub key_id: String,
    /// Curve25519 public key (base64-encoded).
    pub public_key: String,
}

/// Public keys for a single device.
#[derive(Debug, Serialize, FromRow, utoipa::ToSchema)]
pub struct DeviceKeys {
    /// Device ID.
    pub device_id: Uuid,
    /// Device name (if set).
    pub device_name: Option<String>,
    /// Ed25519 signing key (base64-encoded).
    pub identity_key_ed25519: String,
    /// Curve25519 key exchange key (base64-encoded).
    pub identity_key_curve25519: String,
}

/// Request to upload an encrypted key backup.
#[derive(Debug, Deserialize, utoipa::ToSchema)]
pub struct UploadBackupRequest {
    /// Salt used for key derivation (Base64-encoded, must be 16 bytes).
    pub salt: String,
    /// AES-GCM nonce (Base64-encoded, must be 12 bytes).
    pub nonce: String,
    /// Encrypted backup data (Base64-encoded, max 1MB).
    pub ciphertext: String,
    /// Backup version for future compatibility.
    pub version: i32,
}

/// Response containing an encrypted key backup.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BackupResponse {
    /// Salt used for key derivation (Base64-encoded).
    pub salt: String,
    /// AES-GCM nonce (Base64-encoded).
    pub nonce: String,
    /// Encrypted backup data (Base64-encoded).
    pub ciphertext: String,
    /// Backup version.
    pub version: i32,
    /// When the backup was created.
    pub created_at: chrono::DateTime<chrono::Utc>,
}

/// Response for backup status check.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BackupStatusResponse {
    /// Whether a backup exists.
    pub has_backup: bool,
    /// When the backup was created (if exists).
    pub backup_created_at: Option<chrono::DateTime<chrono::Utc>>,
    /// Backup version (if exists).
    pub version: Option<i32>,
}

// ============================================================================
// Constants
// ============================================================================

/// Maximum number of prekeys that can be uploaded in a single request.
/// Prevents denial-of-service attacks by limiting the amount of work per request.
const MAX_PREKEYS_PER_UPLOAD: usize = 100;

/// Body limit of `POST /api/keys/backup`: base64 of the 1 MiB ciphertext cap
/// plus the JSON around it.
const KEY_BACKUP_BODY_LIMIT: usize = 2 * 1024 * 1024;

/// Maximum number of devices a single user can register.
/// Prevents ghost device attacks where an attacker registers many devices
/// to intercept E2EE messages.
const MAX_DEVICES_PER_USER: i64 = 10;

// ============================================================================
// Internal DB Row Types
// ============================================================================

/// Internal struct for fetching device identity keys.
#[derive(Debug, FromRow)]
struct DeviceIdentityKeys {
    identity_key_ed25519: String,
    identity_key_curve25519: String,
}

/// Internal struct for fetching backup data.
#[derive(Debug, FromRow)]
struct BackupRow {
    salt: Vec<u8>,
    nonce: Vec<u8>,
    ciphertext: Vec<u8>,
    version: i32,
    created_at: chrono::DateTime<chrono::Utc>,
}

/// Internal struct for fetching backup status.
#[derive(Debug, FromRow)]
struct BackupStatusRow {
    version: i32,
    created_at: chrono::DateTime<chrono::Utc>,
}

// ============================================================================
// Key Management Handlers
// ============================================================================

/// Upload identity keys and prekeys for a device.
///
/// Creates a new device if the identity key is new, or updates the existing
/// device's `last_seen_at` timestamp. Prekeys are uploaded with `ON CONFLICT
/// DO NOTHING` to avoid duplicate key errors.
///
/// POST /api/keys/upload
#[utoipa::path(
    post,
    path = "/api/keys/upload",
    tag = "crypto",
    request_body = UploadKeysRequest,
    responses(
        (status = 200, description = "Keys uploaded"),
        (status = 403, description = "FULL_SESSION_REQUIRED"),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state, req), fields(user_id = %auth_user.id))]
pub async fn upload_keys(
    State(state): State<AppState>,
    auth_user: AuthUser,
    Json(req): Json<UploadKeysRequest>,
) -> Result<Json<UploadKeysResponse>, AuthError> {
    let user_id = auth_user.id;

    // Validate input lengths to prevent abuse
    if let Some(ref name) = req.device_name {
        if name.len() > 128 {
            return Err(AuthError::Validation(
                "Device name must be 128 characters or less".to_string(),
            ));
        }
    }
    // Validate identity keys are valid base64-encoded curve points
    vc_crypto::types::Ed25519PublicKey::from_base64(&req.identity_key_ed25519)
        .map_err(|_| AuthError::Validation("Invalid Ed25519 identity key".to_string()))?;
    vc_crypto::types::Curve25519PublicKey::from_base64(&req.identity_key_curve25519)
        .map_err(|_| AuthError::Validation("Invalid Curve25519 identity key".to_string()))?;
    if req.one_time_prekeys.len() > MAX_PREKEYS_PER_UPLOAD {
        return Err(AuthError::Validation(format!(
            "Cannot upload more than {MAX_PREKEYS_PER_UPLOAD} prekeys at once"
        )));
    }

    // Check device count limit before inserting a new device.
    // We only enforce this for genuinely new devices (not updates to existing ones).
    let existing_device: Option<(Uuid,)> = sqlx::query_as(
        "SELECT id FROM user_devices WHERE user_id = $1 AND identity_key_curve25519 = $2",
    )
    .bind(user_id)
    .bind(&req.identity_key_curve25519)
    .fetch_optional(&state.db)
    .await
    .map_err(AuthError::Database)?;

    if existing_device.is_none() {
        let device_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM user_devices WHERE user_id = $1")
                .bind(user_id)
                .fetch_one(&state.db)
                .await
                .map_err(AuthError::Database)?;

        if device_count >= MAX_DEVICES_PER_USER {
            return Err(AuthError::Validation(format!(
                "Maximum of {MAX_DEVICES_PER_USER} devices per user exceeded"
            )));
        }
    }

    // Insert or update device
    let device_id: Uuid = sqlx::query_scalar(
        "
        INSERT INTO user_devices (user_id, device_name, identity_key_ed25519, identity_key_curve25519)
        VALUES ($1, $2, $3, $4)
        ON CONFLICT (user_id, identity_key_curve25519)
        DO UPDATE SET last_seen_at = NOW(), device_name = COALESCE(EXCLUDED.device_name, user_devices.device_name)
        RETURNING id
        ",
    )
    .bind(user_id)
    .bind(&req.device_name)
    .bind(&req.identity_key_ed25519)
    .bind(&req.identity_key_curve25519)
    .fetch_one(&state.db)
    .await
    .map_err(AuthError::Database)?;

    // Insert prekeys (skip duplicates and invalid keys)
    let mut prekeys_uploaded = 0;
    let mut prekeys_skipped = 0;
    for prekey in &req.one_time_prekeys {
        // Validate prekey is a valid Curve25519 public key
        if prekey.key_id.len() > 64
            || vc_crypto::types::Curve25519PublicKey::from_base64(&prekey.public_key).is_err()
        {
            prekeys_skipped += 1;
            continue;
        }

        let result = sqlx::query(
            "
            INSERT INTO prekeys (device_id, key_id, public_key)
            VALUES ($1, $2, $3)
            ON CONFLICT (device_id, key_id) DO NOTHING
            ",
        )
        .bind(device_id)
        .bind(&prekey.key_id)
        .bind(&prekey.public_key)
        .execute(&state.db)
        .await
        .map_err(AuthError::Database)?;

        if result.rows_affected() > 0 {
            prekeys_uploaded += 1;
        }
    }

    tracing::info!(
        user_id = %user_id,
        device_id = %device_id,
        prekeys_uploaded = prekeys_uploaded,
        prekeys_skipped = prekeys_skipped,
        "Keys uploaded"
    );

    Ok(Json(UploadKeysResponse {
        device_id,
        prekeys_uploaded,
        prekeys_skipped,
    }))
}

/// Get a user's device keys for encryption.
///
/// Returns all devices and their public identity keys for a given user.
/// This is used when establishing encrypted sessions with another user.
///
/// GET /api/users/:id/keys
#[utoipa::path(
    get,
    path = "/api/users/{user_id}/keys",
    tag = "crypto",
    params(("user_id" = Uuid, Path, description = "User ID")),
    responses(
        (status = 200, description = "User device keys"),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state, auth_user), fields(target_user_id = %user_id))]
pub async fn get_user_keys(
    State(state): State<AppState>,
    auth_user: AuthUser,
    Path(user_id): Path<Uuid>,
) -> Result<Json<UserKeysResponse>, AuthError> {
    // auth_user is required for authentication but not used in this handler
    let _ = auth_user;

    let devices: Vec<DeviceKeys> = sqlx::query_as(
        "
        SELECT
            id as device_id,
            device_name,
            identity_key_ed25519,
            identity_key_curve25519
        FROM user_devices
        WHERE user_id = $1
        ORDER BY last_seen_at DESC
        ",
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await
    .map_err(AuthError::Database)?;

    Ok(Json(UserKeysResponse { devices }))
}

/// Get the current user's own device keys.
///
/// Returns all devices registered for the authenticated user.
///
/// GET /api/keys/devices
#[utoipa::path(
    get,
    path = "/api/keys/devices",
    tag = "crypto",
    responses(
        (status = 200, description = "Own device keys"),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state), fields(user_id = %auth_user.id))]
pub async fn get_own_devices(
    State(state): State<AppState>,
    auth_user: AuthUser,
) -> Result<Json<UserKeysResponse>, AuthError> {
    let devices: Vec<DeviceKeys> = sqlx::query_as(
        "
        SELECT
            id as device_id,
            device_name,
            identity_key_ed25519,
            identity_key_curve25519
        FROM user_devices
        WHERE user_id = $1
        ORDER BY last_seen_at DESC
        ",
    )
    .bind(auth_user.id)
    .fetch_all(&state.db)
    .await
    .map_err(AuthError::Database)?;

    Ok(Json(UserKeysResponse { devices }))
}

/// Claim a prekey for a specific device (atomic).
///
/// Atomically claims one prekey from the specified device using `FOR UPDATE SKIP LOCKED`
/// to ensure concurrent requests don't claim the same prekey. Returns the device's
/// identity keys along with the claimed prekey.
///
/// POST /api/users/:id/keys/claim
#[utoipa::path(
    post,
    path = "/api/users/{user_id}/keys/claim",
    tag = "crypto",
    params(("user_id" = Uuid, Path, description = "User ID")),
    request_body = ClaimPrekeyRequest,
    responses(
        (status = 200, description = "Claimed prekey"),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state), fields(claimer_id = %auth_user.id, target_user_id = %target_user_id))]
pub async fn claim_prekey(
    State(state): State<AppState>,
    auth_user: AuthUser,
    Path(target_user_id): Path<Uuid>,
    Json(req): Json<ClaimPrekeyRequest>,
) -> Result<Json<ClaimPrekeyResponse>, AuthError> {
    let claimer_id = auth_user.id;

    // Get device info and verify it belongs to the target user
    let device: DeviceIdentityKeys = sqlx::query_as(
        "
        SELECT identity_key_ed25519, identity_key_curve25519
        FROM user_devices
        WHERE id = $1 AND user_id = $2
        ",
    )
    .bind(req.device_id)
    .bind(target_user_id)
    .fetch_optional(&state.db)
    .await
    .map_err(AuthError::Database)?
    .ok_or_else(|| AuthError::Validation("Device not found".to_string()))?;

    // Atomically claim one prekey using FOR UPDATE SKIP LOCKED
    // This ensures concurrent requests don't claim the same prekey
    let prekey: Option<ClaimedPrekey> = sqlx::query_as(
        "
        UPDATE prekeys
        SET claimed_at = NOW(), claimed_by = $1
        WHERE id = (
            SELECT id FROM prekeys
            WHERE device_id = $2 AND claimed_at IS NULL
            ORDER BY created_at
            LIMIT 1
            FOR UPDATE SKIP LOCKED
        )
        RETURNING key_id, public_key
        ",
    )
    .bind(claimer_id)
    .bind(req.device_id)
    .fetch_optional(&state.db)
    .await
    .map_err(AuthError::Database)?;

    tracing::info!(
        claimer_id = %claimer_id,
        device_id = %req.device_id,
        prekey_claimed = prekey.is_some(),
        "Prekey claim attempt"
    );

    Ok(Json(ClaimPrekeyResponse {
        device_id: req.device_id,
        identity_key_ed25519: device.identity_key_ed25519,
        identity_key_curve25519: device.identity_key_curve25519,
        one_time_prekey: prekey,
    }))
}

// ============================================================================
// Backup Handlers
// ============================================================================

/// Upload an encrypted key backup.
///
/// Creates or updates the user's encrypted key backup. Only one backup is stored
/// per user (UPSERT pattern). The client is responsible for encrypting the backup
/// using a recovery key before uploading.
///
/// POST /api/keys/backup
#[utoipa::path(
    post,
    path = "/api/keys/backup",
    tag = "crypto",
    request_body = UploadBackupRequest,
    responses(
        (status = 201, description = "Backup stored"),
        (status = 403, description = "FULL_SESSION_REQUIRED: replacing an existing backup, or a first backup other than version 1, needs a full session"),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state, req), fields(user_id = %auth_user.id))]
pub async fn upload_backup(
    State(state): State<AppState>,
    auth_user: AuthUser,
    Json(req): Json<UploadBackupRequest>,
) -> Result<StatusCode, AuthError> {
    let user_id = auth_user.id;

    // Decode and validate base64
    let salt = STANDARD
        .decode(&req.salt)
        .map_err(|_| AuthError::Validation("Invalid salt encoding".into()))?;
    let nonce = STANDARD
        .decode(&req.nonce)
        .map_err(|_| AuthError::Validation("Invalid nonce encoding".into()))?;
    let ciphertext = STANDARD
        .decode(&req.ciphertext)
        .map_err(|_| AuthError::Validation("Invalid ciphertext encoding".into()))?;

    // Validate sizes (match DB constraints)
    if salt.len() != 16 {
        return Err(AuthError::Validation("Salt must be 16 bytes".into()));
    }
    if nonce.len() != 12 {
        return Err(AuthError::Validation("Nonce must be 12 bytes".into()));
    }
    if ciphertext.len() > 1_048_576 {
        // 1MB max
        return Err(AuthError::Validation("Ciphertext too large".into()));
    }

    // C27: a chat-only session may create the account's first backup (the
    // released desktop app offers it after sign-in, always as version 1),
    // never replace one. One statement, so two first uploads at once store
    // exactly one. The row remembers its origin, so a full session can always
    // replace it.
    if auth_user.assurance() != crate::auth::assurance::Assurance::Full {
        if req.version != 1 {
            return Err(AuthError::FullSessionRequired);
        }
        let created = sqlx::query(
            "INSERT INTO key_backups (user_id, salt, nonce, ciphertext, version, created_by_chat_only)
             VALUES ($1, $2, $3, $4, $5, true)
             ON CONFLICT (user_id) DO NOTHING",
        )
        .bind(user_id)
        .bind(&salt)
        .bind(&nonce)
        .bind(&ciphertext)
        .bind(req.version)
        .execute(&state.db)
        .await
        .map_err(AuthError::Database)?
        .rows_affected();
        if created == 0 {
            return Err(AuthError::FullSessionRequired);
        }
        tracing::info!(user_id = %user_id, version = req.version, "First key backup uploaded");
        return Ok(StatusCode::CREATED);
    }

    // Enforce version monotonicity — new version must be strictly greater than
    // existing, unless a chat-only session made the existing one: a full
    // session replaces that with any version.
    let result = sqlx::query(
        r"
        INSERT INTO key_backups (user_id, salt, nonce, ciphertext, version)
        VALUES ($1, $2, $3, $4, $5)
        ON CONFLICT (user_id) DO UPDATE SET
            salt = EXCLUDED.salt,
            nonce = EXCLUDED.nonce,
            ciphertext = EXCLUDED.ciphertext,
            version = EXCLUDED.version,
            created_by_chat_only = false,
            created_at = NOW()
        WHERE key_backups.version < EXCLUDED.version OR key_backups.created_by_chat_only
        ",
    )
    .bind(user_id)
    .bind(&salt)
    .bind(&nonce)
    .bind(&ciphertext)
    .bind(req.version)
    .execute(&state.db)
    .await
    .map_err(AuthError::Database)?;

    if result.rows_affected() == 0 {
        // Either version is not greater than existing, or the insert conflicted
        // Check if a backup already exists with a higher or equal version
        let existing_version: Option<i32> =
            sqlx::query_scalar("SELECT version FROM key_backups WHERE user_id = $1")
                .bind(user_id)
                .fetch_optional(&state.db)
                .await
                .map_err(AuthError::Database)?;

        if let Some(v) = existing_version {
            if req.version <= v {
                return Err(AuthError::Validation(format!(
                    "Backup version must be greater than current version ({v})"
                )));
            }
        }
    }

    tracing::info!(user_id = %user_id, version = req.version, "Key backup uploaded");

    Ok(StatusCode::CREATED)
}

/// Download the user's encrypted key backup.
///
/// Returns the encrypted key backup if one exists. The client is responsible
/// for decrypting the backup using their recovery key.
///
/// GET /api/keys/backup
#[utoipa::path(
    get,
    path = "/api/keys/backup",
    tag = "crypto",
    responses(
        (status = 200, description = "Key backup data"),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state), fields(user_id = %auth_user.id))]
pub async fn get_backup(
    State(state): State<AppState>,
    auth_user: AuthUser,
) -> Result<Json<BackupResponse>, AuthError> {
    let user_id = auth_user.id;

    let backup = sqlx::query_as::<_, BackupRow>(
        r"
        SELECT salt, nonce, ciphertext, version, created_at
        FROM key_backups
        WHERE user_id = $1
        ",
    )
    .bind(user_id)
    .fetch_optional(&state.db)
    .await
    .map_err(AuthError::Database)?
    .ok_or_else(|| AuthError::NotFound("No backup found".into()))?;

    Ok(Json(BackupResponse {
        salt: STANDARD.encode(&backup.salt),
        nonce: STANDARD.encode(&backup.nonce),
        ciphertext: STANDARD.encode(&backup.ciphertext),
        version: backup.version,
        created_at: backup.created_at,
    }))
}

/// Check if user has a key backup.
///
/// Returns the backup status including existence, creation timestamp, and version.
/// This is a lightweight endpoint that doesn't return the actual backup data.
///
/// GET /api/keys/backup/status
#[utoipa::path(
    get,
    path = "/api/keys/backup/status",
    tag = "crypto",
    responses(
        (status = 200, description = "Backup status"),
    ),
    security(("bearer_auth" = [])),
)]
#[tracing::instrument(skip(state), fields(user_id = %auth_user.id))]
pub async fn get_backup_status(
    State(state): State<AppState>,
    auth_user: AuthUser,
) -> Result<Json<BackupStatusResponse>, AuthError> {
    let backup = sqlx::query_as::<_, BackupStatusRow>(
        "SELECT version, created_at FROM key_backups WHERE user_id = $1",
    )
    .bind(auth_user.id)
    .fetch_optional(&state.db)
    .await
    .map_err(AuthError::Database)?;

    Ok(Json(match backup {
        Some(b) => BackupStatusResponse {
            has_backup: true,
            backup_created_at: Some(b.created_at),
            version: Some(b.version),
        },
        None => BackupStatusResponse {
            has_backup: false,
            backup_created_at: None,
            version: None,
        },
    }))
}

// ============================================================================
// Routers
// ============================================================================

/// Create E2EE key management router.
///
/// Routes:
/// - POST /upload - Upload identity keys and prekeys for a device (full session)
/// - GET /backup - Download encrypted key backup
/// - POST /backup - Upload encrypted key backup (replacing one needs a full session)
/// - GET /backup/status - Check backup existence and metadata
/// - GET /devices - Get current user's devices
pub fn router() -> Router<AppState> {
    use axum::handler::Handler;
    use axum::middleware::from_fn;

    use crate::auth::guards::require_full_session;
    // C27: adding a device identity needs a full session; replacing the
    // backup too (checked in `upload_backup`, which lets a chat-only session
    // create the first one). Reading stays open (a new PC restores before it
    // is full).
    Router::new()
        .route(
            "/upload",
            post(upload_keys.layer(from_fn(require_full_session))),
        )
        // The backup ciphertext may be 1 MiB, base64 in JSON: above the
        // server-wide 1 MiB default.
        .route(
            "/backup",
            get(get_backup)
                .post(upload_backup)
                .layer(axum::extract::DefaultBodyLimit::max(KEY_BACKUP_BODY_LIMIT)),
        )
        .route("/backup/status", get(get_backup_status))
        .route("/devices", get(get_own_devices))
}

/// Create user keys router for fetching other users' keys.
///
/// Routes:
/// - GET / - Get a user's device keys
/// - POST /claim - Claim a prekey from a user's device
pub fn user_keys_router() -> Router<AppState> {
    Router::new()
        .route("/", get(get_user_keys))
        .route("/claim", post(claim_prekey))
}
