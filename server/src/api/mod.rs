//! API Router and Application State
//!
//! Central routing configuration and shared state. Feature-specific handlers
//! live in their own top-level modules; this file wires them together.

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, FromRef, State};
use axum::http::{Request, StatusCode};
use axum::middleware::{from_fn, from_fn_with_state, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use axum_tracing_opentelemetry::middleware::{OtelAxumLayer, OtelInResponseLayer};
use fred::interfaces::ClientLike;
use serde::Serialize;
use sqlx::PgPool;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::trace::TraceLayer;
use utoipa::OpenApi;
use utoipa_swagger_ui::SwaggerUi;

use crate::auth::oidc::OidcProviderManager;
use crate::chat::S3Client;
use crate::config::Config;
use crate::email::EmailService;
use crate::moderation::filter_cache::FilterCache;
use crate::ratelimit::{
    rate_limit_by_ip, rate_limit_by_user, with_category, RateLimitCategory, RateLimiter,
};
use crate::voice::{ScreenShareLimiter, SfuServer};
use crate::{
    admin, auth, bots, chat, connectivity, crypto, discovery, favorites, governance, guild,
    incoming_webhooks, moderation, pages, preferences, search, settings, setup, social, voice,
    webhooks, workspaces, ws,
};

/// Shared application state.
#[derive(Clone)]
pub struct AppState {
    /// Database connection pool
    pub db: PgPool,
    /// Redis client
    pub redis: fred::clients::Client,
    /// Server configuration
    pub config: Arc<Config>,
    /// S3 client for file storage (optional)
    pub s3: Option<S3Client>,
    /// SFU server for voice channels
    pub sfu: Arc<SfuServer>,
    /// Rate limiter (optional, uses Redis)
    pub rate_limiter: Option<RateLimiter>,
    /// Screen share limit manager (uses Redis Lua script)
    pub screen_share_limiter: Option<ScreenShareLimiter>,
    /// Email service (optional, requires SMTP configuration)
    pub email: Option<Arc<EmailService>>,
    /// OIDC provider manager (optional, requires MFA encryption key)
    pub oidc_manager: Option<Arc<OidcProviderManager>>,
    /// Per-guild content filter engine cache
    pub filter_cache: Arc<FilterCache>,
    /// Shared HTTP client for outbound requests (geo-IP lookups, etc.)
    pub http_client: reqwest::Client,
    /// Configured push transports (FCM only with a service account)
    pub push: Arc<crate::push::PushService>,
    /// Open WebSocket connections per user and per client IP (caps).
    pub ws_connections: Arc<crate::ws::connection_limit::WsConnectionTracker>,
}

impl FromRef<AppState> for PgPool {
    fn from_ref(state: &AppState) -> Self {
        state.db.clone()
    }
}

/// Configuration for creating a new [`AppState`].
pub struct AppStateConfig {
    pub db: PgPool,
    pub redis: fred::clients::Client,
    pub config: Config,
    pub s3: Option<S3Client>,
    pub sfu: SfuServer,
    pub rate_limiter: Option<RateLimiter>,
    pub screen_share_limiter: Option<ScreenShareLimiter>,
    pub email: Option<EmailService>,
    pub oidc_manager: Option<OidcProviderManager>,
    pub http_client: reqwest::Client,
}

impl AppState {
    /// Create new application state.
    #[must_use]
    pub fn new(cfg: AppStateConfig) -> Self {
        let push = Arc::new(crate::push::PushService::from_config(&cfg.config));
        crate::features::set_screening_enforced(cfg.config.optional_features.screening);
        // Client IPs for the connection caps come from the same trusted
        // proxies as rate limiting (`RATE_LIMIT_TRUSTED_PROXIES`), also when
        // rate limiting itself is off.
        let trusted = cfg.rate_limiter.as_ref().map_or_else(
            || crate::ratelimit::RateLimitConfig::from_env().trusted_proxies,
            |limiter| limiter.config().trusted_proxies.clone(),
        );
        let ws_connections = Arc::new(crate::ws::connection_limit::WsConnectionTracker::new(
            crate::ws::connection_limit::ConnectionLimits {
                per_user: cfg.config.ws_max_connections_per_user,
                per_ip: cfg.config.ws_max_connections_per_ip,
            },
            trusted,
        ));
        Self {
            ws_connections,
            push: push.clone(),
            db: cfg.db,
            redis: cfg.redis.clone(),
            config: Arc::new(cfg.config),
            s3: cfg.s3,
            sfu: Arc::new(
                cfg.sfu
                    .with_call_redis(cfg.redis.clone())
                    .with_call_push(push),
            ),
            rate_limiter: cfg.rate_limiter,
            screen_share_limiter: cfg.screen_share_limiter,
            email: cfg.email.map(Arc::new),
            oidc_manager: cfg.oidc_manager.map(Arc::new),
            filter_cache: Arc::new(FilterCache::new()),
            http_client: cfg.http_client,
        }
    }

    /// Check if S3 storage is configured and available.
    #[must_use]
    pub const fn has_s3(&self) -> bool {
        self.s3.is_some()
    }
}

/// Create the main application router.
pub fn create_router(state: AppState) -> Router {
    // Configure CORS based on allowed origins
    let cors = {
        use axum::http::{header, HeaderName, Method};

        let allowed_methods = [
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ];
        let allowed_headers = [
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            HeaderName::from_static("x-request-id"),
            HeaderName::from_static("x-refresh-token"),
        ];

        let effective_origins = state.config.effective_cors_origins();

        if effective_origins.iter().any(|o| o == "*") {
            // Wildcard `*` mirrors the request Origin, but credentials MUST be
            // disabled in that mode. Mirroring the Origin *with* credentials
            // would let any website make credentialed cross-origin calls (e.g.
            // POST /auth/refresh with the victim's HttpOnly cookie) and read the
            // response — a full session-hijack primitive. Same-origin requests
            // (the actual app) are unaffected: CORS never gates same-origin, so
            // cookies still flow there. Cross-origin callers simply get no
            // credentials. Configure CORS_ALLOWED_ORIGINS explicitly to allow
            // trusted cross-origin credentialed access.
            tracing::warn!(
                "CORS_ALLOWED_ORIGINS='*' mirrors the Origin header with credentials DISABLED; \
                 set explicit origins to enable credentialed cross-origin requests"
            );
            CorsLayer::new()
                .allow_origin(AllowOrigin::mirror_request())
                .allow_methods(allowed_methods)
                .allow_headers(allowed_headers)
                .allow_credentials(false)
        } else {
            // Production mode: restrict to configured origins
            let origins: Vec<_> = effective_origins
                .iter()
                .filter_map(|o| {
                    if let Ok(origin) = o.parse() {
                        Some(origin)
                    } else {
                        tracing::warn!(origin = %o, "Invalid CORS origin in configuration, skipping");
                        None
                    }
                })
                .collect();

            if origins.is_empty() {
                tracing::error!(
                    "No valid CORS origins configured! All cross-origin requests will fail."
                );
            }

            CorsLayer::new()
                .allow_origin(origins)
                .allow_methods(allowed_methods)
                .allow_headers(allowed_headers)
                .allow_credentials(true)
        }
    };

    // Body limit of the routes that accept files (default 50MB); every other
    // route gets DEFAULT_BODY_LIMIT.
    let max_upload_size = state.config.max_upload_size;

    // Social routes with Social rate limit category (20 req/60s)
    let social_routes = social::router()
        .layer(from_fn_with_state(state.clone(), rate_limit_by_user))
        .layer(from_fn(with_category(RateLimitCategory::Social)));

    // Discovery join route with Social rate limit (20 req/60s) — frictionless join needs tighter
    // limit
    let discovery_join_routes = Router::new()
        .nest("/api/discover", discovery::protected_router())
        .layer(from_fn_with_state(state.clone(), rate_limit_by_user))
        .layer(from_fn(with_category(RateLimitCategory::Social)));

    // Other API routes with Write rate limit category (30 req/60s)
    let api_routes = Router::new()
        .nest("/api/channels", chat::channels_router(&state))
        .nest("/api/messages", chat::messages_router(max_upload_size))
        .nest("/api/forum", chat::forum_router(&state))
        .nest("/api/guilds", guild::router(&state))
        .nest(
            "/api/guilds/{id}/filters",
            moderation::filter_handlers::router(),
        )
        .nest("/api/invites", guild::invite_router())
        .nest("/api/pages", pages::platform_pages_router())
        .nest("/api/dm", chat::dm_router(max_upload_size))
        .nest("/api/dm", voice::call_handlers::call_router())
        .nest("/api/voice", voice::router())
        .route(
            "/api/me/data-export",
            get(governance::handlers::get_export_status),
        )
        .route(
            "/api/me/data-export/download",
            get(governance::handlers::download_export),
        )
        .route(
            "/api/me/delete-account/cancel",
            post(governance::handlers::cancel_deletion),
        )
        .nest("/api/me/connection", connectivity::router())
        .nest("/api/me/preferences", preferences::router())
        .route(
            "/api/me/security",
            get(crate::auth::security_overview::get_security),
        )
        .nest("/api/me/security-events", crate::security_events::router())
        .nest("/api/me", crate::auth::recovery_contact::router())
        .merge(crate::auth::account_requests::bearer_router())
        .nest("/api/approvals", crate::approvals::approvals_router(&state))
        .nest("/api/approval-devices", crate::approvals::devices_router())
        .route(
            "/api/me/pins",
            get(chat::pins::list_pins).post(chat::pins::create_pin),
        )
        .route("/api/me/pins/reorder", put(chat::pins::reorder_pins))
        .route(
            "/api/me/pins/{id}",
            put(chat::pins::update_pin).delete(chat::pins::delete_pin),
        )
        .nest("/api/me/favorites", favorites::router())
        .nest("/api/me/workspaces", workspaces::router())
        .nest("/api/me/push-subscriptions", crate::push::router())
        .route("/api/me/unread", get(chat::unread::get_unread_aggregate))
        .route("/api/me/read-all", post(chat::unread::mark_all_read))
        .nest("/api/keys", crypto::router())
        .nest("/api/users/{user_id}/keys", crypto::user_keys_router())
        // Bot management routes (bots + slash commands + gateway intents)
        .nest("/api/applications", bots::router())
        // Incoming (Discord-compatible) webhook management
        .merge(incoming_webhooks::management_router())
        // Webhooks
        .route(
            "/api/applications/{app_id}/webhooks",
            get(webhooks::handlers::list_webhooks).post(webhooks::handlers::create_webhook),
        )
        .route(
            "/api/applications/{app_id}/webhooks/{wh_id}",
            get(webhooks::handlers::get_webhook)
                .patch(webhooks::handlers::update_webhook)
                .delete(webhooks::handlers::delete_webhook),
        )
        .route(
            "/api/applications/{app_id}/webhooks/{wh_id}/test",
            post(webhooks::handlers::test_webhook),
        )
        .route(
            "/api/applications/{app_id}/webhooks/{wh_id}/deliveries",
            get(webhooks::handlers::list_deliveries),
        )
        // Message reactions
        .route(
            "/api/channels/{channel_id}/messages/{message_id}/reactions",
            get(chat::reactions::get_reactions).put(chat::reactions::add_reaction),
        )
        .route(
            "/api/channels/{channel_id}/messages/{message_id}/reactions/{emoji}",
            delete(chat::reactions::remove_reaction),
        )
        // Channel pins
        .route(
            "/api/channels/{channel_id}/pins",
            get(chat::channel_pins::list_channel_pins),
        )
        .route(
            "/api/channels/{channel_id}/messages/{message_id}/pin",
            put(chat::channel_pins::pin_message).delete(chat::channel_pins::unpin_message),
        )
        .layer(from_fn_with_state(state.clone(), rate_limit_by_user))
        .layer(from_fn(with_category(RateLimitCategory::Write)));

    // Search routes with dedicated Search rate limit category (15 req/60s)
    let search_routes = Router::new()
        .route(
            "/api/guilds/{id}/search",
            get(guild::search::search_messages),
        )
        .route("/api/dm/search", get(chat::dm_search::search_dm_messages))
        .nest("/api/search", search::router())
        .layer(from_fn_with_state(state.clone(), rate_limit_by_user))
        .layer(from_fn(with_category(RateLimitCategory::Search)));

    // Data governance routes with DataGovernance rate limit (2 req/60s for mutations)
    let governance_routes = Router::new()
        .route(
            "/api/me/data-export",
            post(governance::handlers::request_export),
        )
        .route(
            "/api/me/delete-account",
            post(governance::handlers::request_deletion),
        )
        .layer(from_fn_with_state(state.clone(), rate_limit_by_user))
        .layer(from_fn(with_category(RateLimitCategory::DataGovernance)));

    // Admin routes (requires auth + system admin)
    // Auth middleware first, then admin router applies require_system_admin internally
    let admin_routes = admin::router(state.clone());

    // Protected routes that require authentication
    let protected_routes = Router::new()
        .merge(api_routes)
        .merge(governance_routes)
        .merge(discovery_join_routes)
        .merge(search_routes)
        .nest("/api", social_routes)
        .route("/api/reports", post(moderation::handlers::create_report))
        .nest("/api/admin", admin_routes)
        .layer(from_fn_with_state(state.clone(), auth::require_auth));

    let app_routes = Router::new()
        // Public guild discovery (browsing, no auth required, IP rate limited)
        .nest(
            "/api/discover",
            discovery::public_router()
                .layer(from_fn_with_state(state.clone(), rate_limit_by_ip))
                .layer(from_fn(with_category(RateLimitCategory::Search))),
        )
        // Public server settings
        .route("/api/settings", get(settings::get_server_settings))
        .route(
            "/api/config/upload-limits",
            get(settings::get_upload_limits),
        )
        .route("/api/config/limits", get(settings::get_instance_limits))
        // Setup routes (status and config are public, complete requires auth)
        .nest("/api/setup", setup::router(state.clone()))
        // Auth routes (pass state for middleware)
        .nest("/auth", auth::router(state.clone()))
        // Protected chat and voice routes
        .merge(protected_routes)
        // Incoming webhook execution (token in the URL is the credential;
        // Discord-compatible). IP rate limited + failed-auth blocked.
        .merge(
            incoming_webhooks::public_router()
                .layer(from_fn_with_state(state.clone(), rate_limit_by_ip))
                .layer(from_fn(with_category(RateLimitCategory::Write))),
        )
        // Public file redirect (presigned S3 URLs)
        .route("/api/files/{*key}", get(chat::files::serve))
        // Custom emoji pictures
        .merge(guild::emojis::public_router())
        // Public message routes (download handles its own auth)
        .nest("/api/messages", chat::messages_public_router(&state))
        // WebSocket (connection attempts rate limited per IP; concurrent
        // connections are capped in the handler)
        .route(
            "/ws",
            get(ws::handler)
                .layer(from_fn_with_state(state.clone(), rate_limit_by_ip))
                .layer(from_fn(with_category(RateLimitCategory::WsConnect))),
        )
        // Bot Gateway WebSocket (uses bot token auth). The login's IP limit
        // and failed-auth block, but in their own bucket and block (the
        // handler checks it): bots and people behind one address cannot
        // lock each other out. The token check is expensive, so
        // unauthenticated attempts must be bounded.
        .route(
            "/api/gateway/bot",
            get(ws::bot_gateway::bot_gateway_handler)
                .layer(from_fn_with_state(state.clone(), rate_limit_by_ip))
                .layer(from_fn(with_category(RateLimitCategory::BotGateway))),
        )
        // API documentation
        .merge(api_docs(state.config.enable_api_docs))
        .layer(OtelInResponseLayer)
        .layer(OtelAxumLayer::default());
    #[cfg(test)]
    let app_routes = app_routes.merge(panic_tests::routes());

    Router::new()
        // Health check
        .route("/health", get(health_check))
        .route(
            "/.well-known/assetlinks.json",
            get(crate::auth::passkeys::assetlinks::assetlinks),
        )
        .merge(app_routes)
        // Middleware
        // Innermost: the answer to a panic passes every layer below, so it
        // is counted and has the CORS, request-id and security headers.
        .layer(CatchPanicLayer::custom(panic_response))
        .layer(from_fn(security_headers))
        .layer(from_fn(http_metrics))
        .layer(TraceLayer::new_for_http().make_span_with(request_span))
        .layer(CompressionLayer::new())
        .layer(cors)
        // Request ID for tracing correlation
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(SetRequestIdLayer::x_request_id(MakeRequestUuid))
        // Small default body limit; the file upload routes (messages, DM
        // icon, guild banner, emoji, avatar) and the key backup set their own.
        .layer(DefaultBodyLimit::max(DEFAULT_BODY_LIMIT))
        // Outermost: take a link signature or a deprecated `?token=` off the
        // download URI before the trace, metrics and request-id layers
        // record it.
        .layer(from_fn(chat::uploads::strip_download_secrets))
        // State
        .with_state(state)
}

/// Request body limit of every route that does not set its own (1 MiB).
///
/// Routes that accept files raise it to `MAX_UPLOAD_SIZE` (`max_upload_size`)
/// or their own limit: message uploads, DM icon, guild banner, emoji,
/// avatar (`max_avatar_size`) and the encrypted key backup (2 MiB).
pub const DEFAULT_BODY_LIMIT: usize = 1024 * 1024;

/// Health check response.
#[derive(Serialize, utoipa::ToSchema)]
pub(crate) struct HealthResponse {
    /// Overall service status ("ok" or "degraded")
    status: &'static str,
    /// Database connectivity status
    database: bool,
    /// Redis connectivity status
    redis: bool,
    /// Whether rate limiting is enabled
    rate_limiting: bool,
}

/// Health check endpoint.
///
/// Verifies connectivity to critical dependencies (database, Redis).
/// Returns "degraded" status if any dependency is unavailable.
#[utoipa::path(
    get,
    path = "/health",
    tag = "health",
    responses(
        (status = 200, description = "Service healthy", body = HealthResponse),
        (status = 503, description = "Service degraded — database or Redis unreachable", body = HealthResponse),
    ),
)]
pub(crate) async fn health_check(
    State(state): State<AppState>,
) -> (StatusCode, Json<HealthResponse>) {
    // Check database connectivity
    let db_ok = sqlx::query("SELECT 1").fetch_one(&state.db).await.is_ok();

    // Check Redis connectivity
    let redis_ok = state.redis.ping::<String>(None).await.is_ok();

    // Determine overall status
    let (status, http_status) = if db_ok && redis_ok {
        ("ok", StatusCode::OK)
    } else {
        ("degraded", StatusCode::SERVICE_UNAVAILABLE)
    };

    (
        http_status,
        Json(HealthResponse {
            status,
            database: db_ok,
            redis: redis_ok,
            rate_limiting: state.rate_limiter.is_some(),
        }),
    )
}

/// The span of a request in the server's own log (level `debug`): method and
/// path, never the query, which can carry one-time values. Name, level and
/// target are those of `tower_http`'s default, so log filters keep working.
fn request_span<B>(request: &Request<B>) -> tracing::Span {
    tracing::debug_span!(
        target: "tower_http::trace::make_span",
        "request",
        method = %request.method(),
        path = %request.uri().path(),
    )
}

/// Answer to a request whose handler panicked. The panic text only goes to
/// the log.
#[allow(clippy::needless_pass_by_value)] // signature given by `CatchPanicLayer`
fn panic_response(panic: Box<dyn std::any::Any + Send>) -> Response {
    tracing::error!(
        panic = crate::util::panic_message(&*panic),
        "Request handler panicked"
    );
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({
            "error": "INTERNAL_ERROR",
            "message": "Internal server error",
        })),
    )
        .into_response()
}

/// Middleware that records request count, latency and 4xx/5xx errors.
///
/// Labels each request with its matched route template (`MatchedPath`, e.g.
/// `/auth/login` or `/api/guilds/{id}`) so the admin Top Routes / Top Errors
/// lists have data. Requests that matched no route get a fixed placeholder.
/// Rejections from inner layers (auth 401/403, rate limit 429) still carry the
/// route because route matching happens before this layer runs.
async fn http_metrics(request: Request<axum::body::Body>, next: Next) -> Response {
    let route = http_route_label(&request);
    let start = std::time::Instant::now();
    let response = next.run(request).await;
    let duration_ms = start.elapsed().as_secs_f64() * 1000.0;
    let status = response.status().as_u16();
    crate::observability::metrics::record_http_request(status, duration_ms, &route);
    response
}

/// Route template for metric labels: the `MatchedPath` (ids stay as
/// `{placeholders}`), or [`UNMATCHED_ROUTE`] when no route matched.
///
/// [`UNMATCHED_ROUTE`]: crate::observability::metrics::UNMATCHED_ROUTE
fn http_route_label<B>(request: &Request<B>) -> String {
    request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map_or_else(
            || crate::observability::metrics::UNMATCHED_ROUTE.to_owned(),
            |p| p.as_str().to_owned(),
        )
}

/// Middleware that adds security headers to all responses.
async fn security_headers(request: Request<axum::body::Body>, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(
        axum::http::header::X_CONTENT_TYPE_OPTIONS,
        axum::http::HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        axum::http::header::X_FRAME_OPTIONS,
        axum::http::HeaderValue::from_static("DENY"),
    );
    // Default policy; a handler that set its own (e.g. `no-referrer` on the
    // desktop SSO hand-back) keeps it.
    if !headers.contains_key(axum::http::header::REFERRER_POLICY) {
        headers.insert(
            axum::http::header::REFERRER_POLICY,
            axum::http::HeaderValue::from_static("strict-origin-when-cross-origin"),
        );
    }
    headers.insert(
        axum::http::HeaderName::from_static("strict-transport-security"),
        axum::http::HeaderValue::from_static("max-age=63072000; includeSubDomains; preload"),
    );
    response
}

/// API documentation routes.
///
/// Serves Swagger UI at `/api/docs` when enabled via `ENABLE_API_DOCS` env var.
/// Defaults to enabled in debug builds, disabled in release builds.
fn api_docs(enable: bool) -> Router<AppState> {
    if !enable {
        return Router::new();
    }
    Router::new().merge(
        SwaggerUi::new("/api/docs")
            .url("/api/docs/openapi.json", crate::openapi::ApiDoc::openapi()),
    )
}

#[cfg(test)]
mod http_metrics_tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::middleware::{from_fn, Next};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use axum::Router;
    use tower::ServiceExt as _;

    use super::http_route_label;

    /// Mirrors `http_metrics`' placement (outermost `Router::layer`) and
    /// reports the label it would record in a response header.
    async fn capture_route(request: Request<Body>, next: Next) -> Response {
        let route = http_route_label(&request);
        let mut response = next.run(request).await;
        response
            .headers_mut()
            .insert("x-test-route", route.parse().expect("header value"));
        response
    }

    /// Stands in for `require_auth` / rate limiting: rejects before the handler.
    async fn reject_unauthorized(_request: Request<Body>, _next: Next) -> Response {
        StatusCode::UNAUTHORIZED.into_response()
    }

    fn app() -> Router {
        let protected = Router::new()
            .nest(
                "/api/guilds",
                Router::new().route("/{id}/channels", get(|| async { "ok" })),
            )
            .layer(from_fn(reject_unauthorized));
        let public = Router::new().nest(
            "/auth",
            Router::new().route("/login", post(|| async { StatusCode::TOO_MANY_REQUESTS })),
        );
        Router::new()
            .merge(Router::new().merge(protected).merge(public))
            .layer(from_fn(capture_route))
    }

    async fn label_for(method: &str, uri: &str) -> (StatusCode, String) {
        let response = app()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("oneshot");
        let route = response
            .headers()
            .get("x-test-route")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        (response.status(), route)
    }

    #[tokio::test]
    async fn auth_rejection_is_labelled_with_route_template_not_raw_uri() {
        let (status, route) = label_for(
            "GET",
            "/api/guilds/3f1c2a7e-0000-4000-8000-000000000001/channels",
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(route, "/api/guilds/{id}/channels");
    }

    #[tokio::test]
    async fn nested_public_route_is_labelled() {
        let (status, route) = label_for("POST", "/auth/login").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(route, "/auth/login");
    }

    #[tokio::test]
    async fn unmatched_request_gets_placeholder() {
        let (status, route) = label_for("GET", "/nope/12345").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(route, crate::observability::metrics::UNMATCHED_ROUTE);
    }
}

#[cfg(test)]
mod panic_tests {
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::routing::get;
    use axum::Router;
    use sqlx::PgPool;
    use tower::ServiceExt as _;

    use super::{create_router, AppState, AppStateConfig};
    use crate::config::Config;

    async fn panicking() -> &'static str {
        panic!("detail for the log")
    }

    /// A route of the real router that panics (test builds only).
    pub(super) fn routes() -> Router<AppState> {
        Router::new().route("/test/panic", get(panicking))
    }

    async fn app(db: PgPool, config: Config) -> Router {
        let redis = crate::db::create_redis_client(&config.redis_url)
            .await
            .expect("test Valkey");
        let sfu =
            crate::voice::SfuServer::new(std::sync::Arc::new(config.clone()), None).expect("SFU");
        create_router(AppState::new(AppStateConfig {
            db,
            redis,
            config,
            s3: None,
            sfu,
            rate_limiter: None,
            screen_share_limiter: None,
            email: None,
            oidc_manager: None,
            http_client: reqwest::Client::new(),
        }))
    }

    /// Down to `debug`, the log names a request by its path only.
    #[sqlx::test]
    async fn a_request_query_is_not_logged(db: PgPool) {
        use std::sync::{Arc, Mutex};
        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let app = app(db, Config::default_for_test()).await;
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .json()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.clone())
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        let request = Request::get("/auth/oidc/callback?code=one-time&state=one-time")
            .body(Body::empty())
            .unwrap();
        app.oneshot(request).await.unwrap();
        drop(guard);
        let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("\"path\":\"/auth/oidc/callback\""), "{log}");
        assert!(log.contains("\"name\":\"request\""), "{log}");
        assert!(!log.contains("one-time"), "{log}");
    }

    #[sqlx::test]
    async fn panic_in_a_handler_is_answered_as_internal_error(db: PgPool) {
        let mut config = Config::default_for_test();
        config.cors_allowed_origins = vec!["https://app.example".to_string()];
        let app = app(db, config).await;
        let get = |uri: &str| {
            Request::get(uri)
                .header("origin", "https://app.example")
                .body(Body::empty())
                .unwrap()
        };

        let resp = app.clone().oneshot(get("/test/panic")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let headers = resp.headers().clone();
        assert_eq!(headers["content-type"], "application/json");
        assert_eq!(
            headers["access-control-allow-origin"],
            "https://app.example"
        );
        assert!(headers.contains_key("x-request-id"));
        assert_eq!(headers["x-content-type-options"], "nosniff");
        let body = axum::body::to_bytes(resp.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({
                "error": "INTERNAL_ERROR",
                "message": "Internal server error",
            })
        );

        // The next request is served as usual.
        let resp = app.oneshot(get("/health")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }
}
