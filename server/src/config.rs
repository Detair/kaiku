//! Server Configuration
//!
//! Loads configuration from environment variables.

use std::env;

use anyhow::{Context, Result};

mod public_origin;
pub use public_origin::{derive_auth_hmac_key, parse_public_url, PublicOrigin};

/// Observability and telemetry configuration.
#[derive(Debug, Clone)]
pub struct ObservabilityConfig {
    /// Whether observability/telemetry is enabled (env: `OBSERVABILITY_ENABLED`, default: false)
    pub enabled: bool,

    /// OpenTelemetry OTLP exporter endpoint (env: `OTEL_EXPORTER_OTLP_ENDPOINT`, default: `"http://localhost:4317"`)
    pub otlp_endpoint: String,

    /// Service name for telemetry (env: `OTEL_SERVICE_NAME`, default: `"vc-server"`)
    pub service_name: String,

    /// Trace sampling ratio (0.0-1.0) (env: `OTEL_TRACES_SAMPLER_ARG`, default: 0.1)
    pub trace_sample_ratio: f64,

    /// Log level filter (env: `RUST_LOG`, default: `"vc_server=info"`)
    pub log_level: String,
}

impl ObservabilityConfig {
    /// Load observability configuration from environment variables.
    pub fn from_env() -> Self {
        Self {
            enabled: env::var("OBSERVABILITY_ENABLED")
                .ok()
                .map(|v| v.to_lowercase() == "true" || v == "1")
                .unwrap_or(false),
            otlp_endpoint: env::var("OTEL_EXPORTER_OTLP_ENDPOINT")
                .unwrap_or_else(|_| "http://localhost:4317".into()),
            service_name: env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| "vc-server".into()),
            trace_sample_ratio: env::var("OTEL_TRACES_SAMPLER_ARG")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.1),
            log_level: env::var("RUST_LOG").unwrap_or_else(|_| "vc_server=info".into()),
        }
    }
}

/// Server configuration loaded from environment variables.
#[derive(Debug, Clone)]
#[allow(clippy::struct_excessive_bools)]
pub struct Config {
    /// Server bind address (e.g., "0.0.0.0:8080")
    pub bind_address: String,

    /// `PostgreSQL` connection URL
    pub database_url: String,

    /// Valkey/Redis connection URL (uses redis:// protocol)
    pub redis_url: String,

    /// Per-command Valkey timeout (`VALKEY_COMMAND_TIMEOUT_MS`, default 3 s).
    /// Commands that get no answer in time fail instead of waiting for Valkey.
    pub valkey_command_timeout: std::time::Duration,

    /// JWT private key (PEM format, base64 encoded) for signing tokens
    pub jwt_private_key: String,

    /// JWT public key (PEM format, base64 encoded) for verifying tokens
    pub jwt_public_key: String,

    /// JWT access token expiry in seconds (default: 900 = 15 min)
    pub jwt_access_expiry: i64,

    /// JWT refresh token expiry in seconds (default: 604800 = 7 days)
    pub jwt_refresh_expiry: i64,

    /// S3-compatible storage endpoint
    pub s3_endpoint: Option<String>,

    /// S3 bucket name
    pub s3_bucket: String,

    /// S3 presigned URL expiry in seconds (default: 300 = 5 minutes).
    ///
    /// A presigned URL keeps working until it expires, even after the
    /// viewer lost access to the channel; clients fetch it right before
    /// use (the response carries `expires_in`), so a short lifetime costs
    /// nothing. A download that started in time is not cut off.
    pub s3_presign_expiry: i64,

    /// Public S3 base URL. When set, links to attachments are presigned URLs
    /// at this address; otherwise see [`Config::storage_is_public`].
    /// Example: `https://kaiku.pmind.de/s3`
    pub s3_public_url: Option<String>,

    /// S3 access key ID (optional, falls back to `AWS_ACCESS_KEY_ID` env var)
    pub s3_access_key: Option<String>,

    /// S3 secret access key (optional, falls back to `AWS_SECRET_ACCESS_KEY` env var)
    pub s3_secret_key: Option<String>,

    /// Allowed MIME types for file uploads (comma-separated)
    pub allowed_mime_types: Option<Vec<String>>,

    /// OIDC issuer URL (optional)
    pub oidc_issuer_url: Option<String>,

    /// OIDC client ID (optional)
    pub oidc_client_id: Option<String>,

    /// OIDC client secret (optional)
    pub oidc_client_secret: Option<String>,

    /// Maximum file upload size in bytes (default: 50MB)
    ///
    /// Request body limit (`DefaultBodyLimit`) of the routes that accept files
    /// (message uploads, DM icon, guild banner, emoji); all other routes use
    /// `api::DEFAULT_BODY_LIMIT` (1 MiB).
    /// Should be ≥ all specific upload limits (avatar, emoji).
    pub max_upload_size: usize,

    /// Maximum avatar size in bytes (user profiles and DM groups, default: 5MB)
    ///
    /// Validated by upload handlers before processing.
    /// Must be ≤ `max_upload_size` to avoid middleware rejection.
    pub max_avatar_size: usize,

    /// Maximum emoji size in bytes (guild custom emojis, default: 256KB)
    ///
    /// Validated by upload handlers before processing.
    /// Must be ≤ `max_upload_size` to avoid middleware rejection.
    pub max_emoji_size: usize,

    /// WebRTC STUN server
    pub stun_server: String,

    /// WebRTC TURN server URLs given to clients (`TURN_SERVER`, comma
    /// separated, e.g. a UDP and a TCP URL of the same coturn). Empty: no
    /// TURN. The SFU itself does not use TURN or STUN (host candidates only).
    pub turn_servers: Vec<String>,

    /// WebRTC TURN username (optional)
    pub turn_username: Option<String>,

    /// WebRTC TURN credential (optional)
    pub turn_credential: Option<String>,

    /// Shared secret for TURN HMAC credential generation (coturn `use-auth-secret` mode).
    /// When set, time-limited credentials are generated per-request instead of using static ones.
    pub turn_shared_secret: Option<String>,

    /// TURN credential TTL in seconds (default: 3600 = 1 hour).
    pub turn_credential_ttl: u64,

    /// Public IP for WebRTC NAT traversal.
    /// Required when the SFU runs behind NAT/Docker so ICE candidates
    /// advertise the reachable IP instead of the container-internal IP.
    pub public_ip: Option<String>,

    /// Lowest UDP port the SFU may bind for ICE/media (`VOICE_UDP_PORT_MIN`).
    /// Set together with `voice_udp_port_max`, or not at all (ephemeral ports).
    pub voice_udp_port_min: Option<u16>,

    /// Highest UDP port the SFU may bind for ICE/media (`VOICE_UDP_PORT_MAX`).
    pub voice_udp_port_max: Option<u16>,

    /// Allowed network interface names for ICE host candidates
    /// (`VOICE_ICE_INTERFACES`). `None` = all interfaces.
    pub voice_ice_interfaces: Option<Vec<String>>,

    /// More addresses clients can reach the voice server on, next to its own
    /// (`VOICE_ADVERTISE_ADDRESSES`): IP addresses or host names. A host name
    /// is looked up for every connection, so it may point to a changing address.
    pub voice_advertise_addresses: Vec<String>,

    /// IP family used for ICE candidates (`VOICE_ICE_IP_FAMILY`, default both).
    pub voice_ice_ip_family: IceIpFamily,

    /// Public base URL of this instance (e.g. "<https://kaiku.example.com>").
    /// Used to build absolute URLs handed to external services (incoming
    /// webhook execute URLs). Falls back to request Host headers when unset.
    pub public_base_url: Option<String>,

    /// Public URL of this server (`PUBLIC_URL`). OIDC providers always
    /// redirect to `{public_url}/auth/oidc/callback`. Always
    /// `Some(public_origin.origin)` now that `PUBLIC_URL` is mandatory.
    pub public_url: Option<String>,

    /// The parsed, mandatory `PUBLIC_URL` origin: the origin inside device
    /// signatures (C26) and the passkey RP host (C29).
    pub public_origin: PublicOrigin,

    /// Server key for keyed hashes of pre-session secrets (DC1:
    /// `AUTH_HMAC_KEY`, else derived from the JWT signing key).
    pub auth_hmac_key: AuthHmacKey,

    /// Password checks and hashes that run at a time (`AUTH_KDF_CONCURRENCY`,
    /// 1 to 64, default 4); each uses 19 MiB of memory.
    pub auth_kdf_concurrency: usize,

    /// The passkey relying party (C29): RP ID = `public_origin.host`, the web
    /// origin and the Android origins (`PASSKEY_ANDROID_APP_IDS`,
    /// `PASSKEY_ANDROID_CERT_SHA256`). Always `Some` from the environment;
    /// test configs start with `None` (routes answer `PASSKEYS_UNAVAILABLE`).
    pub passkeys: Option<std::sync::Arc<crate::auth::passkeys::rp::PasskeyRp>>,

    /// `PASSKEY_ALLOW_RP_ID_CHANGE`: the new `PUBLIC_URL` host whose RP-ID
    /// change may revoke every passkey at startup (DC5). Unset otherwise.
    pub passkey_allow_rp_id_change: Option<String>,

    /// MFA secret encryption key (32-byte hex string)
    pub mfa_encryption_key: Option<String>,

    /// Whether E2EE setup is required before using the app (default: false)
    pub require_e2ee_setup: bool,

    /// Whether to fail open (allow actions) when Redis block checks fail (default: false)
    ///
    /// When false (recommended): Block checks fail-closed, rejecting DMs/calls if Redis is
    /// unavailable. When true: Block checks fail-open, allowing actions if Redis is
    /// unavailable (prioritizes availability).
    pub block_check_fail_open: bool,

    /// Allowed CORS origins (comma-separated, default: "*" for dev)
    /// Set to specific origins in production (e.g., "<https://app.example.com>")
    pub cors_allowed_origins: Vec<String>,

    /// Whether to set the Secure flag on auth cookies (default: true in release, false in debug).
    /// Override via `COOKIE_SECURE` env var.
    pub cookie_secure: bool,

    /// Optional domain for auth cookies. If unset, cookies are scoped to the request host.
    /// Override via `COOKIE_DOMAIN` env var.
    pub cookie_domain: Option<String>,

    /// `SameSite` policy for auth cookies: `lax`, `strict`, or `none` (default: `lax`).
    /// Use `strict` for same-origin deployments, `none` for cross-origin (requires Secure).
    /// Override via `COOKIE_SAMESITE` env var.
    pub cookie_same_site: String,

    /// SMTP server hostname (optional, enables password reset emails)
    pub smtp_host: Option<String>,

    /// SMTP server port (default: 587)
    pub smtp_port: u16,

    /// SMTP username (required if SMTP is enabled)
    pub smtp_username: Option<String>,

    /// SMTP password (required if SMTP is enabled)
    pub smtp_password: Option<String>,

    /// SMTP sender address (e.g., "noreply@example.com")
    pub smtp_from: Option<String>,

    /// SMTP TLS mode: "starttls" (default), "tls", or "none"
    pub smtp_tls: String,

    /// Whether to enable API documentation (Swagger UI) at /api/docs
    ///
    /// Defaults to `true` in debug builds, `false` in release builds.
    /// Override via `ENABLE_API_DOCS` env var ("true"/"1" to enable, "false"/"0" to disable).
    pub enable_api_docs: bool,

    /// Whether to enable the guild discovery endpoint for browsing public guilds.
    ///
    /// Defaults to `true`. Override via `ENABLE_GUILD_DISCOVERY` env var.
    pub enable_guild_discovery: bool,

    /// Oldest client version per platform the server still supports
    /// (`MIN_CLIENT_VERSION_WEB` / `_DESKTOP` / `_ANDROID`), published in
    /// `GET /api/settings`. Unset: no minimum for that platform.
    pub min_client_version: MinClientVersions,

    // ========================================================================
    // Resource Limits
    // ========================================================================
    /// Maximum number of guilds a single user can own (default: 100)
    pub max_guilds_per_user: i64,

    /// Maximum number of members per guild (default: 1000)
    pub max_members_per_guild: i64,

    /// Maximum number of channels per guild (default: 200)
    pub max_channels_per_guild: i64,

    /// Maximum number of roles per guild (default: 50)
    pub max_roles_per_guild: i64,

    /// Maximum number of custom emojis per guild (default: 50)
    pub max_emojis_per_guild: i64,

    /// Maximum number of bot installations per guild (default: 10)
    pub max_bots_per_guild: i64,

    /// Maximum number of webhooks per bot application (default: 5)
    pub max_webhooks_per_app: i64,

    /// Maximum number of personal workspaces per user (default: 20)
    pub max_workspaces_per_user: i64,

    /// Maximum number of entries per workspace (default: 50)
    pub max_entries_per_workspace: i64,

    /// Maximum number of pages per guild (default: 10)
    pub max_pages_per_guild: i64,

    /// Maximum number of revisions per page (default: 25)
    pub max_revisions_per_page: i64,

    /// Observability and telemetry configuration
    pub observability: ObservabilityConfig,

    // ========================================================================
    // Command Center
    // ========================================================================
    /// Deployment environment label (e.g., "production", "staging", "development")
    pub environment: String,

    /// Grafana dashboard URL (optional)
    pub grafana_url: Option<String>,

    /// Tempo tracing UI URL (optional)
    pub tempo_url: Option<String>,

    /// Loki log viewer URL (optional)
    pub loki_url: Option<String>,

    /// Prometheus UI URL (optional)
    pub prometheus_url: Option<String>,

    /// At most this many live sessions per account (`MAX_SESSIONS_PER_USER`,
    /// default 50, B.4); a sign-in beyond ends the least recently used one.
    pub max_sessions_per_user: i64,

    /// WebSocket session re-check interval in seconds (≤ 60, B.4).
    pub session_recheck_secs: u64,

    /// At most this many concurrent WebSocket connections per user
    /// (`WS_MAX_CONNECTIONS_PER_USER`, default 10, at least 1).
    pub ws_max_connections_per_user: usize,

    /// At most this many concurrent WebSocket connections per client IP, IPv6
    /// per /64 (`WS_MAX_CONNECTIONS_PER_IP`, default 30, at least 1).
    pub ws_max_connections_per_ip: usize,

    /// Account-request delay in hours (`ACCOUNT_REQUEST_DELAY_HOURS`,
    /// default 24, 24..=72; SM3, Q1). A recovery contact counts as a
    /// canceller from `confirmed_at` + this delay.
    pub account_request_delay_hours: i64,

    /// FCM service account (env: `FCM_SERVICE_ACCOUNT_FILE` or
    /// `FCM_SERVICE_ACCOUNT_JSON`). `None` = FCM off.
    pub fcm_service_account: Option<crate::push::fcm::ServiceAccountKey>,

    /// FCM API base URL. Not an env var: always the Google endpoint outside
    /// tests, which point it at a local mock.
    pub fcm_api_base: String,

    /// Optional features turned on (env: `KAIKU_OPTIONAL_FEATURES`, comma
    /// list of `forum`, `announcements`, `events`, `screening`). Default: all off.
    pub optional_features: crate::features::OptionalFeatures,

    /// Unknown names found in `KAIKU_OPTIONAL_FEATURES`; logged as warnings at
    /// startup (config loads before logging is initialised).
    pub unknown_optional_features: Vec<String>,

    /// How long a DM call rings before it ends unanswered. Not an env var:
    /// always [`crate::voice::call_service::RING_TIMEOUT_SECS`] outside tests,
    /// which shorten it.
    pub call_ring_timeout_secs: u64,
}

/// Origins presented by the Tauri desktop webview (per platform/webview
/// flavour). They are added to every explicit CORS allow-list automatically.
pub const TAURI_ORIGINS: [&str; 3] = [
    "tauri://localhost",
    "http://tauri.localhost",
    "https://tauri.localhost",
];

impl Config {
    /// Whether object-storage credentials are configured.
    ///
    /// Blank values count as unset, so an empty `AWS_ACCESS_KEY_ID=` from a
    /// compose template disables uploads instead of probing the default AWS
    /// endpoint at startup.
    #[must_use]
    pub fn has_s3_credentials(&self) -> bool {
        s3_credentials_present(self.s3_access_key.as_deref(), self.s3_secret_key.as_deref())
    }

    /// Whether a viewer's browser can reach the object storage, so that file
    /// links may point to it: `S3_PUBLIC_URL` names its public address, or
    /// it is AWS S3 itself (no `S3_ENDPOINT`). A bare `S3_ENDPOINT` is the
    /// address the *server* uses (`http://rustfs:9000` in the bundled
    /// set-up); files then go through this server.
    #[must_use]
    pub const fn storage_is_public(&self) -> bool {
        self.s3_public_url.is_some() || self.s3_endpoint.is_none()
    }

    /// CORS origins the server actually allows.
    ///
    /// A wildcard configuration is returned unchanged (`["*"]`). An explicit
    /// list is extended with [`TAURI_ORIGINS`] (deduplicated), so self-hosters
    /// restricting origins do not have to know the desktop webview origins.
    #[must_use]
    pub fn effective_cors_origins(&self) -> Vec<String> {
        if self.cors_allowed_origins.iter().any(|o| o == "*") {
            return vec!["*".to_string()];
        }
        let mut origins: Vec<String> = Vec::new();
        for origin in self
            .cors_allowed_origins
            .iter()
            .map(String::as_str)
            .chain(TAURI_ORIGINS)
        {
            if !origins.iter().any(|o| o == origin) {
                origins.push(origin.to_string());
            }
        }
        origins
    }

    /// Load configuration from environment variables.
    pub fn from_env() -> Result<Self> {
        let (voice_udp_port_min, voice_udp_port_max) = parse_voice_udp_port_range(
            env_opt("VOICE_UDP_PORT_MIN").as_deref(),
            env_opt("VOICE_UDP_PORT_MAX").as_deref(),
        )?;
        let voice_ice_interfaces =
            parse_voice_ice_interfaces(env_opt("VOICE_ICE_INTERFACES").as_deref());
        let voice_advertise_addresses =
            parse_voice_advertise_addresses(env_opt("VOICE_ADVERTISE_ADDRESSES").as_deref())?;
        let turn_servers = parse_turn_servers(env_opt("TURN_SERVER").as_deref())?;
        let min_client_version = MinClientVersions {
            web: parse_min_client_version(
                "MIN_CLIENT_VERSION_WEB",
                env_opt("MIN_CLIENT_VERSION_WEB").as_deref(),
            )?,
            desktop: parse_min_client_version(
                "MIN_CLIENT_VERSION_DESKTOP",
                env_opt("MIN_CLIENT_VERSION_DESKTOP").as_deref(),
            )?,
            android: parse_min_client_version(
                "MIN_CLIENT_VERSION_ANDROID",
                env_opt("MIN_CLIENT_VERSION_ANDROID").as_deref(),
            )?,
        };
        let voice_ice_ip_family =
            parse_voice_ice_ip_family(env_opt("VOICE_ICE_IP_FAMILY").as_deref())?;
        let fcm_service_account = crate::push::fcm::load_service_account(
            env_opt("FCM_SERVICE_ACCOUNT_FILE"),
            env_opt("FCM_SERVICE_ACCOUNT_JSON"),
        )?;
        let fcm_api_base = crate::push::fcm::FCM_API_BASE.to_string();
        let public_origin = parse_public_url(env_opt("PUBLIC_URL").as_deref())?;
        let jwt_private_key = env::var("JWT_PRIVATE_KEY")
            .context("JWT_PRIVATE_KEY must be set (base64-encoded PEM)")?;
        let auth_hmac_key = AuthHmacKey(derive_auth_hmac_key(
            env_opt("AUTH_HMAC_KEY").as_deref(),
            &jwt_private_key,
        )?);
        let passkeys = crate::auth::passkeys::rp::PasskeyRp::new(
            crate::auth::passkeys::config::PasskeyConfig::new(
                &public_origin,
                env_opt("PASSKEY_ANDROID_APP_IDS").as_deref(),
                env_opt("PASSKEY_ANDROID_CERT_SHA256").as_deref(),
            )?,
        )?;
        let (optional_features, unknown_optional_features) = optional_features_from_env();
        let valkey_command_timeout =
            parse_valkey_command_timeout(env_opt("VALKEY_COMMAND_TIMEOUT_MS").as_deref())?;
        if let Some(key) = &fcm_service_account {
            // Refuse to start with a key the FCM client cannot use.
            crate::push::fcm::FcmClient::new(key.clone(), &fcm_api_base)?;
        }
        let config = Self {
            bind_address: env::var("BIND_ADDRESS").unwrap_or_else(|_| "0.0.0.0:8080".into()),
            database_url: env::var("DATABASE_URL").context("DATABASE_URL must be set")?,
            redis_url: env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into()),
            valkey_command_timeout,
            jwt_private_key,
            jwt_public_key: env::var("JWT_PUBLIC_KEY")
                .context("JWT_PUBLIC_KEY must be set (base64-encoded PEM)")?,
            jwt_access_expiry: env::var("JWT_ACCESS_EXPIRY")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(900),
            jwt_refresh_expiry: env::var("JWT_REFRESH_EXPIRY")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(604800),
            s3_endpoint: env_opt("S3_ENDPOINT"),
            s3_bucket: env::var("S3_BUCKET").unwrap_or_else(|_| "voicechat".into()),
            s3_public_url: env_opt("S3_PUBLIC_URL"),
            s3_presign_expiry: env::var("S3_PRESIGN_EXPIRY")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(300) // 5 minutes
                .clamp(1, 604_800), // a storage signs for a week at most
            s3_access_key: env_opt("AWS_ACCESS_KEY_ID"),
            s3_secret_key: env_opt("AWS_SECRET_ACCESS_KEY"),
            allowed_mime_types: env::var("ALLOWED_MIME_TYPES").ok().map(|s| {
                s.split(',')
                    .map(|t| t.trim().to_string())
                    .filter(|t| !t.is_empty())
                    .collect()
            }),
            oidc_issuer_url: env_opt("OIDC_ISSUER_URL"),
            oidc_client_id: env_opt("OIDC_CLIENT_ID"),
            oidc_client_secret: env_opt("OIDC_CLIENT_SECRET"),
            max_upload_size: env::var("MAX_UPLOAD_SIZE")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(50 * 1024 * 1024), // 50MB
            max_avatar_size: env::var("MAX_AVATAR_SIZE")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(5 * 1024 * 1024), // 5MB
            max_emoji_size: env::var("MAX_EMOJI_SIZE")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(256 * 1024), // 256KB
            // Empty = unset: browsers refuse a connection with an empty URL.
            stun_server: env_opt("STUN_SERVER")
                .unwrap_or_else(|| "stun:stun.l.google.com:19302".into()),
            turn_servers,
            turn_username: env::var("TURN_USERNAME").ok().filter(|s| !s.is_empty()),
            turn_credential: env::var("TURN_CREDENTIAL").ok().filter(|s| !s.is_empty()),
            turn_shared_secret: env::var("TURN_SHARED_SECRET")
                .ok()
                .filter(|s| !s.is_empty()),
            turn_credential_ttl: env::var("TURN_CREDENTIAL_TTL")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(3600),
            public_ip: env_opt("PUBLIC_IP"),
            voice_udp_port_min,
            voice_udp_port_max,
            voice_ice_interfaces,
            voice_advertise_addresses,
            voice_ice_ip_family,
            public_base_url: env_opt("PUBLIC_BASE_URL"),
            public_url: Some(public_origin.origin.clone()),
            public_origin,
            auth_hmac_key,
            auth_kdf_concurrency: parse_auth_kdf_concurrency(
                env_opt("AUTH_KDF_CONCURRENCY").as_deref(),
            )?,
            passkeys: Some(std::sync::Arc::new(passkeys)),
            passkey_allow_rp_id_change: env_opt("PASSKEY_ALLOW_RP_ID_CHANGE")
                .map(|h| h.trim().to_ascii_lowercase()),
            mfa_encryption_key: env_opt("MFA_ENCRYPTION_KEY"),
            require_e2ee_setup: env::var("REQUIRE_E2EE_SETUP")
                .ok()
                .map(|v| v.to_lowercase() == "true" || v == "1")
                .unwrap_or(false),
            block_check_fail_open: env::var("BLOCK_CHECK_FAIL_OPEN")
                .ok()
                .map(|v| v.to_lowercase() == "true" || v == "1")
                .unwrap_or(false),
            cors_allowed_origins: env::var("CORS_ALLOWED_ORIGINS")
                .ok()
                .map(|s| {
                    s.split(',')
                        .map(|o| o.trim().to_string())
                        .filter(|o| !o.is_empty())
                        .collect()
                })
                .unwrap_or_else(|| vec!["*".to_string()]),
            cookie_secure: env::var("COOKIE_SECURE")
                .ok()
                .map(|v| v.to_lowercase() == "true" || v == "1")
                .unwrap_or(!cfg!(debug_assertions)),
            cookie_domain: env::var("COOKIE_DOMAIN").ok().filter(|d| !d.is_empty()),
            cookie_same_site: {
                let value = env::var("COOKIE_SAMESITE")
                    .unwrap_or_else(|_| "lax".to_string())
                    .to_lowercase();
                anyhow::ensure!(
                    matches!(value.as_str(), "lax" | "strict" | "none"),
                    "Invalid COOKIE_SAMESITE value '{value}'. Must be one of: lax, strict, none"
                );
                value
            },
            smtp_host: env_opt("SMTP_HOST"),
            smtp_port: env::var("SMTP_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(587),
            smtp_username: env_opt("SMTP_USERNAME"),
            smtp_password: env_opt("SMTP_PASSWORD"),
            smtp_from: env_opt("SMTP_FROM"),
            smtp_tls: env::var("SMTP_TLS").unwrap_or_else(|_| "starttls".into()),
            enable_api_docs: env::var("ENABLE_API_DOCS")
                .ok()
                .map(|v| v.to_lowercase() == "true" || v == "1")
                .unwrap_or(cfg!(debug_assertions)),
            enable_guild_discovery: env::var("ENABLE_GUILD_DISCOVERY")
                .ok()
                .map(|v| v.to_lowercase() == "true" || v == "1")
                .unwrap_or(true),
            min_client_version,
            max_guilds_per_user: env::var("MAX_GUILDS_PER_USER")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(100)
                .max(1),
            max_members_per_guild: env::var("MAX_MEMBERS_PER_GUILD")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1000)
                .max(1),
            max_channels_per_guild: env::var("MAX_CHANNELS_PER_GUILD")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(200)
                .max(1),
            max_roles_per_guild: env::var("MAX_ROLES_PER_GUILD")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(50)
                .max(1),
            max_emojis_per_guild: env::var("MAX_EMOJIS_PER_GUILD")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(50)
                .max(1),
            max_bots_per_guild: env::var("MAX_BOTS_PER_GUILD")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(10)
                .max(1),
            max_webhooks_per_app: env::var("MAX_WEBHOOKS_PER_APP")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(5)
                .max(1),
            max_workspaces_per_user: env::var("MAX_WORKSPACES_PER_USER")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(20)
                .max(1),
            max_entries_per_workspace: env::var("MAX_ENTRIES_PER_WORKSPACE")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(50)
                .max(1),
            max_pages_per_guild: env::var("MAX_PAGES_PER_GUILD")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(10)
                .max(1),
            max_revisions_per_page: env::var("MAX_REVISIONS_PER_PAGE")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(25)
                .max(1),
            observability: ObservabilityConfig::from_env(),
            environment: env::var("KAIKU_ENV").unwrap_or_else(|_| "production".into()),
            grafana_url: env_opt("GRAFANA_URL"),
            tempo_url: env_opt("TEMPO_URL"),
            loki_url: env_opt("LOKI_URL"),
            prometheus_url: env_opt("PROMETHEUS_URL"),
            max_sessions_per_user: parse_max_sessions(env_opt("MAX_SESSIONS_PER_USER").as_deref())?,
            account_request_delay_hours: parse_request_delay(
                env_opt("ACCOUNT_REQUEST_DELAY_HOURS").as_deref(),
            )?,
            session_recheck_secs: DEFAULT_SESSION_RECHECK_SECS,
            ws_max_connections_per_user: parse_ws_cap(
                "WS_MAX_CONNECTIONS_PER_USER",
                env_opt("WS_MAX_CONNECTIONS_PER_USER").as_deref(),
                crate::ws::connection_limit::DEFAULT_MAX_CONNECTIONS_PER_USER,
            )?,
            ws_max_connections_per_ip: parse_ws_cap(
                "WS_MAX_CONNECTIONS_PER_IP",
                env_opt("WS_MAX_CONNECTIONS_PER_IP").as_deref(),
                crate::ws::connection_limit::DEFAULT_MAX_CONNECTIONS_PER_IP,
            )?,
            fcm_service_account,
            fcm_api_base,
            optional_features,
            unknown_optional_features,
            call_ring_timeout_secs: crate::voice::call_service::RING_TIMEOUT_SECS,
        };

        // SameSite=None requires the Secure flag — browsers reject the cookie otherwise
        anyhow::ensure!(
            config.cookie_same_site != "none" || config.cookie_secure,
            "COOKIE_SAMESITE=none requires COOKIE_SECURE=true; \
             browsers will reject the refresh cookie without the Secure flag"
        );

        // Sovereignty check: a self-hosted deployment that runs its own TURN
        // (coturn) but still points STUN at Google leaks every client's IP
        // discovery to a third party — defeating the point of self-hosting.
        // coturn serves STUN on the same host/port as TURN, so the operator
        // can almost always point STUN at it. Warn loudly rather than fail,
        // since some operators deliberately use a public STUN.
        if stun_leaks_with_self_hosted_turn(
            &config.stun_server,
            config.turn_servers.first().map(String::as_str),
        ) {
            tracing::warn!(
                stun_server = %config.stun_server,
                "TURN is self-hosted but STUN still points at Google's public \
                 server — client IP discovery is leaking to a third party. Set \
                 STUN_SERVER to your coturn endpoint (e.g. stun:<your-domain>:3478)."
            );
        }

        Ok(config)
    }

    /// Check if OIDC is configured.
    #[must_use]
    pub const fn has_oidc(&self) -> bool {
        self.oidc_issuer_url.is_some()
            && self.oidc_client_id.is_some()
            && self.oidc_client_secret.is_some()
    }

    /// Check if SMTP is configured for sending emails (password reset, etc.).
    #[must_use]
    pub const fn has_smtp(&self) -> bool {
        self.smtp_host.is_some()
            && self.smtp_username.is_some()
            && self.smtp_password.is_some()
            && self.smtp_from.is_some()
    }

    /// Check if TURN is configured.
    #[must_use]
    pub const fn has_turn(&self) -> bool {
        !self.turn_servers.is_empty()
    }

    /// Create a default configuration for testing.
    ///
    /// Respects `DATABASE_URL` and `REDIS_URL` environment variables (for CI),
    /// falling back to local dev defaults.
    #[must_use]
    pub fn default_for_test() -> Self {
        let database_url = std::env::var("DATABASE_URL").unwrap_or_else(|_| {
            "postgresql://voicechat:voicechat_dev@localhost:5433/voicechat".into()
        });
        let redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://localhost:6379".into());

        Self {
            bind_address: "127.0.0.1:8080".into(),
            database_url,
            redis_url,
            valkey_command_timeout: crate::db::DEFAULT_VALKEY_COMMAND_TIMEOUT,
            // Test RSA key pair (2048-bit, generated for testing only)
            jwt_private_key: TEST_JWT_PRIVATE_KEY.into(),
            jwt_public_key: TEST_JWT_PUBLIC_KEY.into(),
            jwt_access_expiry: 900,
            jwt_refresh_expiry: 604800,
            s3_endpoint: None,
            s3_bucket: "test-bucket".into(),
            s3_public_url: None,
            s3_presign_expiry: 3600,
            s3_access_key: None,
            s3_secret_key: None,
            allowed_mime_types: None,
            max_upload_size: 50 * 1024 * 1024,
            max_avatar_size: 5 * 1024 * 1024,
            max_emoji_size: 256 * 1024,
            oidc_issuer_url: None,
            oidc_client_id: None,
            oidc_client_secret: None,
            stun_server: "stun:stun.l.google.com:19302".into(),
            turn_servers: Vec::new(),
            turn_username: None,
            turn_credential: None,
            turn_shared_secret: None,
            turn_credential_ttl: 3600,
            public_ip: None,
            voice_udp_port_min: None,
            voice_udp_port_max: None,
            voice_ice_interfaces: None,
            voice_advertise_addresses: Vec::new(),
            voice_ice_ip_family: IceIpFamily::Both,
            public_base_url: None,
            public_url: Some(TEST_PUBLIC_ORIGIN.into()),
            public_origin: PublicOrigin {
                origin: TEST_PUBLIC_ORIGIN.into(),
                host: "chat.example.com".into(),
            },
            auth_kdf_concurrency: crate::auth::kdf::DEFAULT_CONCURRENCY,
            auth_hmac_key: AuthHmacKey(
                derive_auth_hmac_key(None, TEST_JWT_PRIVATE_KEY).expect("test HMAC key derives"),
            ),
            passkeys: None,
            passkey_allow_rp_id_change: None,
            mfa_encryption_key: Some(TEST_MFA_ENCRYPTION_KEY.into()),
            require_e2ee_setup: false,
            block_check_fail_open: false,
            cors_allowed_origins: vec!["*".to_string()],
            cookie_secure: false,
            cookie_domain: None,
            cookie_same_site: "lax".to_string(),
            smtp_host: None,
            smtp_port: 587,
            smtp_username: None,
            smtp_password: None,
            smtp_from: None,
            smtp_tls: "starttls".into(),
            enable_api_docs: true,
            enable_guild_discovery: true,
            min_client_version: MinClientVersions::default(),
            max_guilds_per_user: 100,
            max_members_per_guild: 1000,
            max_channels_per_guild: 200,
            max_roles_per_guild: 50,
            max_emojis_per_guild: 50,
            max_bots_per_guild: 10,
            max_webhooks_per_app: 5,
            max_workspaces_per_user: 20,
            max_entries_per_workspace: 50,
            max_pages_per_guild: 10,
            max_revisions_per_page: 25,
            observability: ObservabilityConfig {
                enabled: false,
                otlp_endpoint: "http://localhost:4317".into(),
                service_name: "vc-server".into(),
                trace_sample_ratio: 0.1,
                log_level: "vc_server=info".into(),
            },
            environment: "test".into(),
            grafana_url: None,
            tempo_url: None,
            loki_url: None,
            prometheus_url: None,
            max_sessions_per_user: DEFAULT_MAX_SESSIONS_PER_USER,
            account_request_delay_hours: DEFAULT_ACCOUNT_REQUEST_DELAY_HOURS,
            session_recheck_secs: DEFAULT_SESSION_RECHECK_SECS,
            ws_max_connections_per_user:
                crate::ws::connection_limit::DEFAULT_MAX_CONNECTIONS_PER_USER,
            ws_max_connections_per_ip: crate::ws::connection_limit::DEFAULT_MAX_CONNECTIONS_PER_IP,
            fcm_service_account: None,
            fcm_api_base: crate::push::fcm::FCM_API_BASE.into(),
            optional_features: crate::features::OptionalFeatures::default(),
            unknown_optional_features: Vec::new(),
            call_ring_timeout_secs: crate::voice::call_service::RING_TIMEOUT_SECS,
        }
    }
}

/// Default `MAX_SESSIONS_PER_USER` (B.4).
pub const DEFAULT_MAX_SESSIONS_PER_USER: i64 = 50;
/// Default (and maximum) WebSocket session re-check interval (B.4).
pub const DEFAULT_SESSION_RECHECK_SECS: u64 = 60;

/// `MAX_SESSIONS_PER_USER`: an integer 1..=1000; unset = 50. Anything else
/// refuses startup.
/// Default account-request delay (SM3).
pub const DEFAULT_ACCOUNT_REQUEST_DELAY_HOURS: i64 = 24;

fn parse_request_delay(raw: Option<&str>) -> Result<i64> {
    let Some(raw) = raw.map(str::trim) else {
        return Ok(DEFAULT_ACCOUNT_REQUEST_DELAY_HOURS);
    };
    match raw.parse::<i64>() {
        Ok(n) if (24..=72).contains(&n) => Ok(n),
        _ => anyhow::bail!("ACCOUNT_REQUEST_DELAY_HOURS must be an integer from 24 to 72"),
    }
}

/// A WebSocket connection cap: a positive integer, `default` when unset.
fn parse_ws_cap(name: &str, raw: Option<&str>, default: usize) -> Result<usize> {
    let Some(raw) = raw.map(str::trim) else {
        return Ok(default);
    };
    match raw.parse::<usize>() {
        Ok(n) if n >= 1 => Ok(n),
        _ => anyhow::bail!("{name} must be a positive integer"),
    }
}

fn parse_max_sessions(raw: Option<&str>) -> Result<i64> {
    let Some(raw) = raw.map(str::trim) else {
        return Ok(DEFAULT_MAX_SESSIONS_PER_USER);
    };
    match raw.parse::<i64>() {
        Ok(n) if (1..=1000).contains(&n) => Ok(n),
        _ => anyhow::bail!("MAX_SESSIONS_PER_USER must be an integer from 1 to 1000"),
    }
}

/// Origin of [`Config::default_for_test`] (documentation domain).
const TEST_PUBLIC_ORIGIN: &str = "https://chat.example.com";

/// The pre-session HMAC key (DC1). `Debug` never prints it.
#[derive(Clone)]
pub struct AuthHmacKey(pub [u8; 32]);

impl AuthHmacKey {
    /// The key bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl std::fmt::Debug for AuthHmacKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[REDACTED]")
    }
}

// Test Ed25519 key pair - DO NOT USE IN PRODUCTION
// Generated with: openssl genpkey -algorithm Ed25519 -out ed25519_private.pem
//                 openssl pkey -in ed25519_private.pem -pubout -out ed25519_public.pem
// Then base64-encoded for storage in environment variables

/// Test private key (base64-encoded PEM) - Ed25519
const TEST_JWT_PRIVATE_KEY: &str = "LS0tLS1CRUdJTiBQUklWQVRFIEtFWS0tLS0tCk1DNENBUUF3QlFZREsyVndCQ0lFSUZuUDFodDNNcjlkOGJyYW4zV2IyTGFxSStqd2NnY0V4YXp2V0pQNWUrSG8KLS0tLS1FTkQgUFJJVkFURSBLRVktLS0tLQo=";

/// Test public key (base64-encoded PEM) - Ed25519
const TEST_JWT_PUBLIC_KEY: &str = "LS0tLS1CRUdJTiBQVUJMSUMgS0VZLS0tLS0KTUNvd0JRWURLMlZ3QXlFQW80TlJjVnQ2ajF3OHRCWUtxUEJzS0krNUZVREkwVGtJaHF4WWlud05TRlU9Ci0tLS0tRU5EIFBVQkxJQyBLRVktLS0tLQo=";

/// Test MFA encryption key (32-byte hex) - DO NOT USE IN PRODUCTION
/// Generated with: openssl rand -hex 32
const TEST_MFA_ENCRYPTION_KEY: &str =
    "a4f8e2d1b7c9036f5e8d4a2b1c7f9e3d6a8b5c2d4e7f1a3b9c6d8e2f5a7b4c1d";

/// `KAIKU_OPTIONAL_FEATURES` → (enabled set, unknown names). Unset = all off.
fn optional_features_from_env() -> (crate::features::OptionalFeatures, Vec<String>) {
    crate::features::OptionalFeatures::parse(
        &env::var("KAIKU_OPTIONAL_FEATURES").unwrap_or_default(),
    )
}

/// Read an optional env var, treating unset AND empty/whitespace as `None`.
///
/// Compose `.env` templates declare optional vars as `NAME=` (empty string);
/// `env::var().ok()` surfaces that as `Some("")`, which downstream code takes
/// as "configured" — e.g. OIDC env seeding created a broken provider with an
/// empty issuer URL on the beta server.
fn env_opt(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// Exclusive upper bound for `VALKEY_COMMAND_TIMEOUT_MS`: the WebSocket
/// pub/sub setup must fail on its own before its 5 s ready timeout.
const MAX_VALKEY_COMMAND_TIMEOUT_MS: u64 = 5000;

/// Parse `VALKEY_COMMAND_TIMEOUT_MS`: milliseconds in `1..5000`; unset means
/// [`crate::db::DEFAULT_VALKEY_COMMAND_TIMEOUT`]. Anything else refuses
/// startup (`0` would disable the timeout).
fn parse_valkey_command_timeout(raw: Option<&str>) -> Result<std::time::Duration> {
    let Some(raw) = raw.map(str::trim) else {
        return Ok(crate::db::DEFAULT_VALKEY_COMMAND_TIMEOUT);
    };
    match raw.parse::<u64>() {
        Ok(ms) if ms > 0 && ms < MAX_VALKEY_COMMAND_TIMEOUT_MS => {
            Ok(std::time::Duration::from_millis(ms))
        }
        _ => anyhow::bail!(
            "Invalid VALKEY_COMMAND_TIMEOUT_MS value '{raw}'. Must be a number of milliseconds \
             from 1 to {} (below the 5000 ms WebSocket ready timeout)",
            MAX_VALKEY_COMMAND_TIMEOUT_MS - 1
        ),
    }
}

/// Parse `AUTH_KDF_CONCURRENCY`: a number from 1 to 64; unset means
/// [`crate::auth::kdf::DEFAULT_CONCURRENCY`]. Anything else refuses startup.
fn parse_auth_kdf_concurrency(raw: Option<&str>) -> Result<usize> {
    use crate::auth::kdf::{DEFAULT_CONCURRENCY, MAX_CONCURRENCY};
    let Some(raw) = raw.map(str::trim) else {
        return Ok(DEFAULT_CONCURRENCY);
    };
    match raw.parse::<usize>() {
        Ok(n) if (1..=MAX_CONCURRENCY).contains(&n) => Ok(n),
        _ => anyhow::bail!(
            "Invalid AUTH_KDF_CONCURRENCY value '{raw}'. Must be a number from 1 to {MAX_CONCURRENCY}"
        ),
    }
}

/// IP family allowed for ICE candidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IceIpFamily {
    V4,
    V6,
    #[default]
    Both,
}

/// Parse `VOICE_ICE_INTERFACES`: comma-separated names, trimmed, empty entries
/// dropped; an empty list means unset (all interfaces).
fn parse_voice_ice_interfaces(raw: Option<&str>) -> Option<Vec<String>> {
    let names: Vec<String> = raw?
        .split(',')
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .collect();
    (!names.is_empty()).then_some(names)
}

/// Parse `VOICE_ADVERTISE_ADDRESSES`: comma-separated IP addresses and host
/// names, without scheme or port; empty entries are dropped.
fn parse_voice_advertise_addresses(raw: Option<&str>) -> Result<Vec<String>> {
    let mut addresses = Vec::new();
    for entry in raw.unwrap_or_default().split(',').map(str::trim) {
        if entry.is_empty() {
            continue;
        }
        let is_ip = entry.parse::<std::net::IpAddr>().is_ok();
        // A URL host of digits and dots is read as an IPv4 address, so a
        // mistyped address does not pass as a name.
        let is_name = matches!(url::Host::parse(entry), Ok(url::Host::Domain(_)));
        if !is_ip && !is_name {
            anyhow::bail!(
                "Invalid VOICE_ADVERTISE_ADDRESSES entry '{entry}'. Use IP addresses or host \
                 names without scheme or port, separated by commas"
            );
        }
        addresses.push(entry.to_owned());
    }
    Ok(addresses)
}

/// Parse `VOICE_ICE_IP_FAMILY`: `v4` | `v6` | `both` (case-insensitive).
fn parse_voice_ice_ip_family(raw: Option<&str>) -> Result<IceIpFamily> {
    match raw.map(|v| v.trim().to_lowercase()).as_deref() {
        None | Some("both") => Ok(IceIpFamily::Both),
        Some("v4") => Ok(IceIpFamily::V4),
        Some("v6") => Ok(IceIpFamily::V6),
        Some(other) => anyhow::bail!(
            "Invalid VOICE_ICE_IP_FAMILY value '{other}'. Must be one of: v4, v6, both"
        ),
    }
}

/// Both S3 credential halves present and non-blank.
fn s3_credentials_present(access: Option<&str>, secret: Option<&str>) -> bool {
    let present = |v: Option<&str>| v.is_some_and(|v| !v.trim().is_empty());
    present(access) && present(secret)
}

#[cfg(test)]
mod s3_credentials_tests {
    use super::s3_credentials_present;

    #[test]
    fn blank_s3_credentials_count_as_unset() {
        assert!(!s3_credentials_present(None, None));
        assert!(!s3_credentials_present(Some(""), Some("")));
        assert!(!s3_credentials_present(Some("  "), Some("secret")));
        assert!(!s3_credentials_present(Some("key"), Some("")));
        assert!(!s3_credentials_present(Some("key"), None));
        assert!(s3_credentials_present(Some("key"), Some("secret")));
    }
}

#[cfg(test)]
mod voice_ice_filter_tests {
    use super::*;

    #[test]
    fn interfaces_are_trimmed_and_empty_means_unset() {
        assert_eq!(parse_voice_ice_interfaces(None), None);
        assert_eq!(parse_voice_ice_interfaces(Some(" , ,")), None);
        assert_eq!(
            parse_voice_ice_interfaces(Some(" eth0, ,wt0 ")),
            Some(vec!["eth0".to_string(), "wt0".to_string()])
        );
    }

    #[test]
    fn advertised_addresses_are_ips_or_names() {
        assert!(parse_voice_advertise_addresses(None).unwrap().is_empty());
        assert_eq!(
            parse_voice_advertise_addresses(Some(" 192.168.1.20, ,chat.example.com,fd00::1"))
                .unwrap(),
            ["192.168.1.20", "chat.example.com", "fd00::1"]
        );
        for bad in [
            "https://chat.example.com",
            "chat.example.com:10000",
            "192.168.1.300",
            "a b",
        ] {
            let err = parse_voice_advertise_addresses(Some(bad))
                .unwrap_err()
                .to_string();
            assert!(err.contains("VOICE_ADVERTISE_ADDRESSES"), "{bad}: {err}");
        }
    }

    #[test]
    fn ip_family_parses_case_insensitively() {
        assert_eq!(parse_voice_ice_ip_family(None).unwrap(), IceIpFamily::Both);
        assert_eq!(
            parse_voice_ice_ip_family(Some("V4")).unwrap(),
            IceIpFamily::V4
        );
        assert_eq!(
            parse_voice_ice_ip_family(Some("v6")).unwrap(),
            IceIpFamily::V6
        );
        assert_eq!(
            parse_voice_ice_ip_family(Some("Both")).unwrap(),
            IceIpFamily::Both
        );
    }

    #[test]
    fn ip_family_rejects_invalid_value() {
        let err = parse_voice_ice_ip_family(Some("ipv4"))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("VOICE_ICE_IP_FAMILY") && err.contains("v4, v6, both"),
            "{err}"
        );
    }
}

const VOICE_UDP_RANGE_ERROR: &str =
    "VOICE_UDP_PORT_MIN and VOICE_UDP_PORT_MAX must be set together and min <= max";

/// Parse the optional SFU UDP port range. Both bounds or neither; `min <= max`.
/// Pure over its inputs so it is testable without touching process env.
fn parse_voice_udp_port_range(
    min: Option<&str>,
    max: Option<&str>,
) -> Result<(Option<u16>, Option<u16>)> {
    match (min, max) {
        (None, None) => Ok((None, None)),
        (Some(min), Some(max)) => {
            let min: u16 = min.trim().parse().context(VOICE_UDP_RANGE_ERROR)?;
            let max: u16 = max.trim().parse().context(VOICE_UDP_RANGE_ERROR)?;
            anyhow::ensure!(
                min >= 1,
                "{VOICE_UDP_RANGE_ERROR} (ports must be within 1-65535)"
            );
            anyhow::ensure!(min <= max, VOICE_UDP_RANGE_ERROR);
            Ok((Some(min), Some(max)))
        }
        _ => anyhow::bail!(VOICE_UDP_RANGE_ERROR),
    }
}

#[cfg(test)]
mod voice_udp_range_tests {
    use super::parse_voice_udp_port_range;

    #[test]
    fn config_rejects_half_set_udp_range() {
        for (min, max) in [(Some("50000"), None), (None, Some("50010"))] {
            let err = parse_voice_udp_port_range(min, max).unwrap_err();
            assert_eq!(
                err.to_string(),
                "VOICE_UDP_PORT_MIN and VOICE_UDP_PORT_MAX must be set together and min <= max"
            );
        }
    }

    #[test]
    fn config_rejects_inverted_udp_range() {
        let err = parse_voice_udp_port_range(Some("50010"), Some("50000")).unwrap_err();
        assert_eq!(
            err.to_string(),
            "VOICE_UDP_PORT_MIN and VOICE_UDP_PORT_MAX must be set together and min <= max"
        );
    }

    #[test]
    fn udp_range_rejects_port_zero() {
        let err = parse_voice_udp_port_range(Some("0"), Some("50010")).unwrap_err();
        assert!(err.to_string().contains("1-65535"), "{err}");
        assert!(parse_voice_udp_port_range(Some("0"), Some("0")).is_err());
    }

    #[test]
    fn udp_range_accepts_valid_and_unset() {
        assert_eq!(
            parse_voice_udp_port_range(None, None).unwrap(),
            (None, None)
        );
        assert_eq!(
            parse_voice_udp_port_range(Some("50000"), Some("50000")).unwrap(),
            (Some(50000), Some(50000))
        );
    }
}

#[cfg(test)]
mod optional_features_env_tests {
    use super::optional_features_from_env;
    use crate::features::OptionalFeatures;

    #[test]
    fn kaiku_optional_features_is_read_from_env() {
        // Only this test touches the variable; keep every case in one test.
        let var = "KAIKU_OPTIONAL_FEATURES";
        std::env::remove_var(var);
        assert_eq!(
            optional_features_from_env(),
            (OptionalFeatures::default(), Vec::new())
        );
        std::env::set_var(var, "forum,screening,typo");
        assert_eq!(
            optional_features_from_env(),
            (
                OptionalFeatures {
                    forum: true,
                    screening: true,
                    ..OptionalFeatures::default()
                },
                vec!["typo".to_string()]
            )
        );
        std::env::remove_var(var);
    }
}

#[cfg(test)]
mod env_opt_tests {
    use super::env_opt;

    #[test]
    fn unset_empty_and_whitespace_are_none() {
        // Env mutation is process-global; keep all cases in one test to
        // avoid parallel-test interference on the same variable.
        let var = "KAIKU_TEST_ENV_OPT";
        std::env::remove_var(var);
        assert_eq!(env_opt(var), None);
        std::env::set_var(var, "");
        assert_eq!(env_opt(var), None);
        std::env::set_var(var, "   ");
        assert_eq!(env_opt(var), None);
        std::env::set_var(var, "https://issuer.example.com");
        assert_eq!(env_opt(var), Some("https://issuer.example.com".to_owned()));
        std::env::remove_var(var);
    }
}

/// Minimum supported client version per platform (see
/// [`Config::min_client_version`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, utoipa::ToSchema)]
pub struct MinClientVersions {
    /// Web client.
    pub web: Option<String>,
    /// Desktop app.
    pub desktop: Option<String>,
    /// Android app.
    pub android: Option<String>,
}

/// `TURN_SERVER`: one URL or several separated by commas, each a TURN URI
/// as in RFC 7065: `turn:` or `turns:`, a host (name, IPv4 or `[IPv6]`), an
/// optional port 1–65535 and an optional `?transport=udp|tcp`. Anything
/// else (including a list of only separators) stops the start with an
/// error, because browsers refuse to create a connection with it.
fn parse_turn_servers(raw: Option<&str>) -> Result<Vec<String>> {
    let Some(raw) = raw.filter(|r| !r.trim().is_empty()) else {
        return Ok(Vec::new());
    };
    let urls: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .enumerate()
        .map(|(i, url)| {
            // Named by position: the entry itself may hold a credential.
            anyhow::ensure!(
                is_turn_uri(url),
                "TURN_SERVER: non-empty entry {} is not a valid turn: or turns: URL \
                 (host[:port][?transport=udp|tcp], no user info; list several URLs separated \
                 by commas)",
                i + 1
            );
            Ok(url.to_owned())
        })
        .collect::<Result<_>>()?;
    anyhow::ensure!(!urls.is_empty(), "TURN_SERVER contains no URL");
    Ok(urls)
}

/// RFC 7065 `turnURI` (scheme, host, port, transport) without user info.
fn is_turn_uri(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("turn:")
        .or_else(|| lower.strip_prefix("turns:"))
    else {
        return false;
    };
    let (authority, query) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    if let Some(query) = query {
        if !matches!(query, "transport=udp" | "transport=tcp") {
            return false;
        }
    }
    let (host, port, bracketed) = if let Some(v6) = authority.strip_prefix('[') {
        let Some((addr, after)) = v6.split_once(']') else {
            return false;
        };
        if addr.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        match after {
            "" => (addr, None, true),
            p => match p.strip_prefix(':') {
                Some(port) => (addr, Some(port), true),
                None => return false,
            },
        }
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p), false),
            None => (authority, None, false),
        }
    };
    let host_ok = bracketed
        || !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'));
    let port_ok = port.is_none_or(|p| p.parse::<u16>().is_ok_and(|n| n > 0) && !p.starts_with('+'));
    host_ok && port_ok
}

/// A minimum client version in `SemVer` 2.0 syntax without build metadata:
/// `MAJOR.MINOR.PATCH` (numbers without leading zeros) with an optional
/// pre-release of dot-separated identifiers (`[0-9A-Za-z-]`, numeric ones
/// without leading zeros), e.g. `1.0.0`, `1.0.0-rc.6`, `1.0.0-beta-1`.
/// Unset or empty: `None`.
fn parse_min_client_version(name: &str, raw: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = raw.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let numeric = |n: &str| {
        !n.is_empty()
            && n.bytes().all(|b| b.is_ascii_digit())
            && (n.len() == 1 || !n.starts_with('0'))
            && n.parse::<u64>().is_ok()
    };
    let (core, pre) = match raw.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (raw, None),
    };
    let numbers: Vec<&str> = core.split('.').collect();
    let core_ok = numbers.len() == 3 && numbers.iter().all(|n| numeric(n));
    let pre_ok = pre.is_none_or(|p| {
        p.split('.').all(|id| {
            !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && (!id.bytes().all(|b| b.is_ascii_digit()) || numeric(id))
        })
    });
    anyhow::ensure!(
        core_ok && pre_ok,
        "{name} must be a version like 1.0.0 or 1.0.0-rc.6, got {raw:?}"
    );
    Ok(Some(raw.to_owned()))
}

#[cfg(test)]
mod client_facing_voice_config_tests {
    use super::{parse_min_client_version, parse_turn_servers};

    #[test]
    fn turn_server_accepts_one_url_or_a_list() {
        assert!(parse_turn_servers(None).unwrap().is_empty());
        assert!(parse_turn_servers(Some(" ")).unwrap().is_empty());
        assert_eq!(
            parse_turn_servers(Some("turn:turn.example.test:3478")).unwrap(),
            ["turn:turn.example.test:3478"]
        );
        assert_eq!(
            parse_turn_servers(Some(
                "turn:t.example.test:3478, turn:t.example.test:3478?transport=tcp,,turns:t.example.test:443"
            ))
            .unwrap(),
            [
                "turn:t.example.test:3478",
                "turn:t.example.test:3478?transport=tcp",
                "turns:t.example.test:443"
            ]
        );
    }

    #[test]
    fn turn_server_rejects_other_urls() {
        for bad in [
            "stun:t.example.test:3478",
            "t.example.test:3478",
            "turn:",
            "turn:?transport=tcp",
            "turns::443",
            "https://t.example.test",
            "turn://t.example.test:3478",
            "turn:t.example.test:99999",
            "turn:t.example.test:3478?transport=sctp",
            "turn:t example.test",
        ] {
            let err = parse_turn_servers(Some(bad)).unwrap_err().to_string();
            assert!(err.contains("TURN_SERVER"), "{bad}: {err}");
        }
        assert!(parse_turn_servers(Some("turn:ok.example.test,stun:x")).is_err());
        assert!(parse_turn_servers(Some(" , ")).is_err(), "only separators");
        assert_eq!(
            parse_turn_servers(Some("turn:[2001:db8::1]:3478?transport=udp")).unwrap(),
            ["turn:[2001:db8::1]:3478?transport=udp"]
        );
    }

    /// A rejected entry is named by its position, never echoed (it may hold
    /// a pasted credential).
    #[test]
    fn turn_server_error_does_not_echo_the_entry() {
        let err = parse_turn_servers(Some(
            "turn:ok.example.test,turn:user:hunter2@t.example.test",
        ))
        .unwrap_err()
        .to_string();
        assert!(!err.contains("hunter2"), "{err}");
        assert!(err.contains("TURN_SERVER") && err.contains('2'), "{err}");
    }

    #[test]
    fn min_client_version_is_a_plain_version() {
        let p = |v| parse_min_client_version("MIN_CLIENT_VERSION_WEB", v);
        assert_eq!(p(None).unwrap(), None);
        assert_eq!(p(Some("")).unwrap(), None);
        assert_eq!(p(Some("1.0.0")).unwrap().as_deref(), Some("1.0.0"));
        assert_eq!(
            p(Some("1.0.0-beta-1")).unwrap().as_deref(),
            Some("1.0.0-beta-1")
        );
        assert_eq!(
            p(Some("1.0.0-rc.0.x-y")).unwrap().as_deref(),
            Some("1.0.0-rc.0.x-y")
        );
        assert_eq!(
            p(Some("1.0.0-rc.6")).unwrap().as_deref(),
            Some("1.0.0-rc.6")
        );
        for bad in [
            "1.0",
            "v1.0.0",
            "1.0.0-",
            "1.0.0-rc..1",
            "1.0.x",
            "latest",
            "01.0.0",
            "1.00.0",
            "1.0.0-rc.01",
            "99999999999999999999.0.0",
        ] {
            let err = p(Some(bad)).unwrap_err().to_string();
            assert!(err.contains("MIN_CLIENT_VERSION_WEB"), "{bad}: {err}");
        }
    }
}

/// Returns true when a self-hosted TURN server is configured but STUN still
/// points at Google's public server — a sovereignty leak (client IP
/// discovery goes to a third party). Pure helper so the condition is unit
/// tested without a tracing subscriber.
fn stun_leaks_with_self_hosted_turn(stun_server: &str, turn_server: Option<&str>) -> bool {
    turn_server.is_some() && stun_server.contains("stun.l.google.com")
}

#[cfg(test)]
mod stun_sovereignty_tests {
    use super::stun_leaks_with_self_hosted_turn;

    #[test]
    fn google_stun_with_self_hosted_turn_leaks() {
        assert!(stun_leaks_with_self_hosted_turn(
            "stun:stun.l.google.com:19302",
            Some("turn:chat.example.com:3478"),
        ));
    }

    #[test]
    fn self_hosted_stun_does_not_leak() {
        assert!(!stun_leaks_with_self_hosted_turn(
            "stun:chat.example.com:3478",
            Some("turn:chat.example.com:3478"),
        ));
    }

    #[test]
    fn google_stun_without_turn_is_not_flagged() {
        // No self-hosted TURN configured — using public STUN is a deliberate
        // choice, not a leak to warn about.
        assert!(!stun_leaks_with_self_hosted_turn(
            "stun:stun.l.google.com:19302",
            None,
        ));
    }
}

#[cfg(test)]
mod cors_origin_tests {
    use super::{Config, TAURI_ORIGINS};

    fn config_with(origins: &[&str]) -> Config {
        let mut config = Config::default_for_test();
        config.cors_allowed_origins = origins.iter().map(|o| (*o).to_string()).collect();
        config
    }

    #[test]
    fn effective_origins_add_tauri_to_explicit_list() {
        let origins = config_with(&["https://a"]).effective_cors_origins();
        assert!(origins.contains(&"https://a".to_string()));
        for o in TAURI_ORIGINS {
            assert!(origins.contains(&o.to_string()), "missing {o}");
        }
        assert_eq!(origins.len(), 1 + TAURI_ORIGINS.len());
    }

    #[test]
    fn effective_origins_deduplicate_tauri_entries() {
        let origins = config_with(&["tauri://localhost", "https://a"]).effective_cors_origins();
        assert_eq!(origins.len(), 1 + TAURI_ORIGINS.len());
    }

    #[test]
    fn effective_origins_keep_wildcard() {
        assert_eq!(config_with(&["*"]).effective_cors_origins(), vec!["*"]);
    }
}

#[cfg(test)]
mod valkey_command_timeout_tests {
    use std::time::Duration;

    use super::{parse_valkey_command_timeout, Config};

    #[test]
    fn defaults_to_three_seconds() {
        assert_eq!(
            parse_valkey_command_timeout(None).unwrap(),
            Duration::from_secs(3)
        );
        assert_eq!(
            Config::default_for_test().valkey_command_timeout,
            Duration::from_secs(3)
        );
    }

    #[test]
    fn accepts_milliseconds() {
        assert_eq!(
            parse_valkey_command_timeout(Some(" 1500 ")).unwrap(),
            Duration::from_millis(1500)
        );
    }

    #[test]
    fn rejects_values_not_below_the_websocket_ready_timeout() {
        assert_eq!(
            parse_valkey_command_timeout(Some("4999")).unwrap(),
            Duration::from_millis(4999)
        );
        for raw in ["5000", "30000"] {
            let err = parse_valkey_command_timeout(Some(raw))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("VALKEY_COMMAND_TIMEOUT_MS") && err.contains("5000"),
                "{raw}: {err}"
            );
        }
    }

    #[test]
    fn rejects_invalid_values_at_startup() {
        for raw in ["0", "-1", "3s", "abc", "1.5"] {
            let err = parse_valkey_command_timeout(Some(raw))
                .unwrap_err()
                .to_string();
            assert!(err.contains("VALKEY_COMMAND_TIMEOUT_MS"), "{raw}: {err}");
        }
    }
}

#[cfg(test)]
mod auth_kdf_concurrency_tests {
    use super::{parse_auth_kdf_concurrency, Config};

    #[test]
    fn defaults_to_four_and_accepts_one_to_sixty_four() {
        assert_eq!(parse_auth_kdf_concurrency(None).unwrap(), 4);
        assert_eq!(Config::default_for_test().auth_kdf_concurrency, 4);
        assert_eq!(parse_auth_kdf_concurrency(Some(" 1 ")).unwrap(), 1);
        assert_eq!(parse_auth_kdf_concurrency(Some("64")).unwrap(), 64);
    }

    #[test]
    fn refuses_anything_else_at_startup() {
        for raw in ["0", "65", "-1", "four", "2.5"] {
            let err = parse_auth_kdf_concurrency(Some(raw))
                .unwrap_err()
                .to_string();
            assert!(err.contains("AUTH_KDF_CONCURRENCY"), "{raw}: {err}");
        }
    }
}

#[cfg(test)]
mod ws_cap_tests {
    use super::{parse_ws_cap, Config};

    #[test]
    fn defaults_are_ten_per_user_and_thirty_per_ip() {
        let config = Config::default_for_test();
        assert_eq!(config.ws_max_connections_per_user, 10);
        assert_eq!(config.ws_max_connections_per_ip, 30);
        assert_eq!(parse_ws_cap("X", None, 10).unwrap(), 10);
    }

    #[test]
    fn accepts_positive_and_refuses_zero_or_garbage() {
        assert_eq!(parse_ws_cap("X", Some(" 4 "), 10).unwrap(), 4);
        for raw in ["0", "-1", "ten", ""] {
            let err = parse_ws_cap("WS_MAX_CONNECTIONS_PER_IP", Some(raw), 30)
                .unwrap_err()
                .to_string();
            assert!(err.contains("WS_MAX_CONNECTIONS_PER_IP"), "{raw}: {err}");
        }
    }
}
