//! Server Settings API
//!
//! Public endpoint for retrieving server configuration that clients need.

use axum::extract::State;
use axum::Json;
use serde::Serialize;

use crate::api::AppState;
use crate::db::{get_auth_methods_allowed, AuthMethodsConfig, PublicOidcProvider};

/// Public server settings response.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct ServerSettingsResponse {
    /// Whether E2EE setup is required before using the app.
    pub require_e2ee_setup: bool,
    /// Whether OIDC login is available.
    pub oidc_enabled: bool,
    /// List of available OIDC providers (public info only).
    pub oidc_providers: Vec<PublicOidcProvider>,
    /// Which auth methods are enabled.
    pub auth_methods: AuthMethodsConfig,
    /// Registration policy: "open", "`invite_only`", or "closed".
    pub registration_policy: String,
    /// True while the server has no account: the first registration needs
    /// the one-time setup code (`setup_code`), whatever the policy says.
    /// A response without this field (older server) means false.
    pub setup_code_required: bool,
    /// Optional features turned on for this server (`KAIKU_OPTIONAL_FEATURES`).
    /// Clients hide what is off; a response without this field (older server)
    /// means every feature is on.
    pub features: FeaturesResponse,
    /// Whether the public server browser is on (`ENABLE_GUILD_DISCOVERY`).
    /// Clients hide discovery options when it is off; a response without
    /// this field (older server) means it is on.
    pub guild_discovery: bool,
    /// Oldest client version this server supports, per platform (`web`,
    /// `desktop`, `android`); `null` where none is set. Clients below it ask
    /// the user to update. A response without this field (older server)
    /// means no minimum.
    pub min_client_version: crate::config::MinClientVersions,
}

/// Optional features in [`ServerSettingsResponse`] (C22 wire form).
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct FeaturesResponse {
    pub forum_channels: bool,
    pub announcement_channels: bool,
    pub scheduled_events: bool,
    pub membership_screening: bool,
}

impl From<crate::features::OptionalFeatures> for FeaturesResponse {
    fn from(f: crate::features::OptionalFeatures) -> Self {
        Self {
            forum_channels: f.forum,
            announcement_channels: f.announcements,
            scheduled_events: f.events,
            membership_screening: f.screening,
        }
    }
}

/// Get server settings (public endpoint).
///
/// GET /api/settings
#[utoipa::path(
    get,
    path = "/api/settings",
    tag = "settings",
    responses(
        (status = 200, description = "Server settings", body = ServerSettingsResponse),
    ),
)]
pub async fn get_server_settings(State(state): State<AppState>) -> Json<ServerSettingsResponse> {
    let auth_methods = get_auth_methods_allowed(&state.db)
        .await
        .unwrap_or_default();

    let oidc_providers = if auth_methods.oidc {
        if let Some(ref manager) = state.oidc_manager {
            manager.retry_missing(&state.db);
            manager.list_public().await
        } else {
            vec![]
        }
    } else {
        vec![]
    };

    let registration_policy = crate::db::get_config_value(&state.db, "registration_policy")
        .await
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_else(|| "open".to_string());

    let setup_code_required = match state.db.acquire().await {
        Ok(mut conn) => crate::setup::code::no_accounts(&mut conn)
            .await
            .unwrap_or(false),
        Err(_) => false,
    };

    Json(ServerSettingsResponse {
        require_e2ee_setup: state.config.require_e2ee_setup,
        oidc_enabled: auth_methods.oidc && !oidc_providers.is_empty(),
        oidc_providers,
        auth_methods,
        registration_policy,
        setup_code_required,
        features: state.config.optional_features.into(),
        guild_discovery: state.config.enable_guild_discovery,
        min_client_version: state.config.min_client_version.clone(),
    })
}

/// Instance resource limits response (public).
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct InstanceLimitsResponse {
    pub max_guilds_per_user: i64,
    pub max_members_per_guild: i64,
    pub max_channels_per_guild: i64,
    pub max_roles_per_guild: i64,
    pub max_emojis_per_guild: i64,
    pub max_bots_per_guild: i64,
    pub max_webhooks_per_app: i64,
    pub max_workspaces_per_user: i64,
    pub max_entries_per_workspace: i64,
    pub max_pages_per_guild: i64,
    pub max_revisions_per_page: i64,
    pub max_upload_size: usize,
}

/// Get instance resource limits (public endpoint).
///
/// Returns the configured resource limits so clients can display them.
///
/// GET /api/config/limits
#[utoipa::path(
    get,
    path = "/api/config/limits",
    tag = "settings",
    responses(
        (status = 200, body = InstanceLimitsResponse),
    ),
)]
pub async fn get_instance_limits(State(state): State<AppState>) -> Json<InstanceLimitsResponse> {
    Json(InstanceLimitsResponse {
        max_guilds_per_user: state.config.max_guilds_per_user,
        max_members_per_guild: state.config.max_members_per_guild,
        max_channels_per_guild: state.config.max_channels_per_guild,
        max_roles_per_guild: state.config.max_roles_per_guild,
        max_emojis_per_guild: state.config.max_emojis_per_guild,
        max_bots_per_guild: state.config.max_bots_per_guild,
        max_webhooks_per_app: state.config.max_webhooks_per_app,
        max_workspaces_per_user: state.config.max_workspaces_per_user,
        max_entries_per_workspace: state.config.max_entries_per_workspace,
        max_pages_per_guild: state.config.max_pages_per_guild,
        max_revisions_per_page: state.config.max_revisions_per_page,
        max_upload_size: state.config.max_upload_size,
    })
}

/// File upload size limits response.
#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct UploadLimitsResponse {
    /// Maximum avatar size in bytes (user profiles and DM groups).
    pub max_avatar_size: usize,
    /// Maximum emoji size in bytes (guild custom emojis).
    pub max_emoji_size: usize,
    /// Maximum attachment size in bytes (message attachments).
    pub max_upload_size: usize,
}

/// Get file upload size limits (public endpoint).
///
/// Returns the configured maximum file sizes for different upload types.
/// Clients should validate file sizes against these limits before attempting upload.
///
/// GET /api/config/upload-limits
#[utoipa::path(
    get,
    path = "/api/config/upload-limits",
    tag = "settings",
    responses(
        (status = 200, description = "Upload limits"),
    ),
)]
pub async fn get_upload_limits(State(state): State<AppState>) -> Json<UploadLimitsResponse> {
    Json(UploadLimitsResponse {
        max_avatar_size: state.config.max_avatar_size,
        max_emoji_size: state.config.max_emoji_size,
        max_upload_size: state.config.max_upload_size,
    })
}
