//! Rate limiting configuration.

use std::collections::HashSet;

use tracing::warn;

use super::ip::TrustedProxies;

/// Configuration for the rate limiting system.
#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    /// Whether rate limiting is enabled
    pub enabled: bool,
    /// Prefix for Redis keys (e.g., "canis:rl")
    pub redis_key_prefix: String,
    /// Whether authentication limits also let requests through while Valkey
    /// is unavailable (general limits always do; see
    /// `RateLimiter::allow_during_outage`).
    pub fail_open: bool,
    /// Proxies whose forwarded headers are trusted (default: none)
    pub trusted_proxies: TrustedProxies,
    /// IP addresses that bypass rate limiting
    pub allowlist: HashSet<String>,
    /// Per-category rate limits
    pub limits: RateLimits,
}

/// Rate limits for each category.
#[derive(Debug, Clone)]
pub struct RateLimits {
    /// Login attempts
    pub auth_login: LimitConfig,
    /// Registration attempts
    pub auth_register: LimitConfig,
    /// Password reset requests
    pub auth_password_reset: LimitConfig,
    /// Other auth operations (token refresh, etc.)
    pub auth_other: LimitConfig,
    /// Approval routes per user (`RATE_LIMIT_APPROVAL_LOGIN`, C26).
    pub approval_login: LimitConfig,
    /// Public enrolment and device-key sign-in per IP (`RATE_LIMIT_AUTH_FLOW`).
    pub auth_flow: LimitConfig,
    /// The start of an account request per IP (`RATE_LIMIT_AUTH_REQUEST_START`).
    pub auth_request_start: LimitConfig,
    /// Public passkey endpoints per IP (`RATE_LIMIT_AUTH_PASSKEY`, B.5).
    pub auth_passkey: LimitConfig,
    /// Write operations (create/update/delete)
    pub write: LimitConfig,
    /// Social operations (friend requests, invites)
    pub social: LimitConfig,
    /// Read operations (fetch data)
    pub read: LimitConfig,
    /// WebSocket connection attempts
    pub ws_connect: LimitConfig,
    /// WebSocket message rate
    pub ws_message: LimitConfig,
    /// Voice channel join attempts
    pub voice_join: LimitConfig,
    /// Search operations
    pub search: LimitConfig,
    /// Data governance operations (export, deletion)
    pub data_governance: LimitConfig,
    /// Incoming webhook execution (per-webhook-id)
    pub webhook_execute: LimitConfig,
    /// Failed authentication tracking
    pub failed_auth: FailedAuthConfig,
    /// Failed auth as `LimitConfig` (for consistency in `get_limit_config`)
    /// This is computed from `failed_auth` config.
    pub failed_auth_as_limit: LimitConfig,
}

/// Configuration for a single rate limit.
#[derive(Debug, Clone)]
pub struct LimitConfig {
    /// Maximum requests allowed in the window
    pub requests: u32,
    /// Window duration in seconds
    pub window_secs: u64,
}

/// Configuration for failed authentication tracking.
#[derive(Debug, Clone)]
pub struct FailedAuthConfig {
    /// Maximum failed attempts before blocking
    pub max_failures: u32,
    /// Duration to block in seconds after max failures
    pub block_duration_secs: u64,
    /// Window for counting failures in seconds
    pub window_secs: u64,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            redis_key_prefix: "canis:rl".to_string(),
            // Security: authentication limits fail closed by default while Valkey
            // is unavailable. RATE_LIMIT_FAIL_OPEN=true opens them too.
            fail_open: false,
            trusted_proxies: TrustedProxies::default(),
            allowlist: HashSet::new(),
            limits: RateLimits::default(),
        }
    }
}

impl Default for RateLimits {
    fn default() -> Self {
        let failed_auth = FailedAuthConfig {
            max_failures: 10,
            block_duration_secs: 900,
            window_secs: 300,
        };
        Self {
            auth_login: LimitConfig {
                requests: 3,
                window_secs: 60,
            },
            auth_register: LimitConfig {
                requests: 5,
                window_secs: 60,
            },
            auth_password_reset: LimitConfig {
                requests: 2,
                window_secs: 60,
            },
            auth_other: LimitConfig {
                requests: 40,
                window_secs: 60,
            },
            approval_login: LimitConfig {
                requests: 30,
                window_secs: 60,
            },
            auth_flow: LimitConfig {
                requests: 60,
                window_secs: 60,
            },
            auth_request_start: LimitConfig {
                requests: 5,
                window_secs: 60,
            },
            auth_passkey: LimitConfig {
                requests: 60,
                window_secs: 60,
            },
            write: LimitConfig {
                requests: 60,
                window_secs: 60,
            },
            social: LimitConfig {
                requests: 40,
                window_secs: 60,
            },
            read: LimitConfig {
                requests: 2000,
                window_secs: 60,
            },
            // New WebSocket connections per client address. After a server
            // restart every device of a household behind one address
            // reconnects at once (5 people x 3 devices = 15), possibly twice
            // within the minute if the first attempt lands before the server
            // is up; 60 leaves room for that and equals twice the per-address
            // socket cap (30).
            ws_connect: LimitConfig {
                requests: 60,
                window_secs: 60,
            },
            ws_message: LimitConfig {
                requests: 120,
                window_secs: 60,
            },
            voice_join: LimitConfig {
                requests: 10,
                window_secs: 60,
            },
            search: LimitConfig {
                requests: 30,
                window_secs: 60,
            },
            data_governance: LimitConfig {
                requests: 2,
                window_secs: 60,
            },
            // Discord parity: ~5 executions per 2 seconds per webhook
            webhook_execute: LimitConfig {
                requests: 5,
                window_secs: 2,
            },
            failed_auth_as_limit: LimitConfig {
                requests: failed_auth.max_failures,
                window_secs: failed_auth.window_secs,
            },
            failed_auth,
        }
    }
}

impl RateLimitConfig {
    /// Creates configuration from environment variables.
    ///
    /// Environment variables:
    /// - `RATE_LIMIT_ENABLED`: Enable/disable rate limiting (default: true)
    /// - `RATE_LIMIT_PREFIX`: Redis key prefix (default: "canis:rl")
    /// - `RATE_LIMIT_FAIL_OPEN`: Also fail open for authentication limits while Valkey is
    ///   unavailable (default: false)
    /// - `RATE_LIMIT_TRUSTED_PROXIES`: Comma-separated CIDRs/IPs of proxies whose
    ///   `X-Forwarded-For`/`X-Real-IP` headers are trusted (default: none)
    /// - `RATE_LIMIT_TRUST_PROXY`: Deprecated and ignored (logs a warning)
    /// - `RATE_LIMIT_ALLOWLIST`: Comma-separated IP allowlist
    /// - `RATE_LIMIT_AUTH_LOGIN`: Login limit as "`requests,window_secs`"
    /// - `RATE_LIMIT_AUTH_REGISTER`: Register limit as "`requests,window_secs`"
    /// - `RATE_LIMIT_AUTH_PASSWORD_RESET`: Password reset limit as "`requests,window_secs`"
    /// - `RATE_LIMIT_AUTH_OTHER`: Other auth limit as "`requests,window_secs`"
    /// - `RATE_LIMIT_AUTH_REQUEST_START`: Account request starts as "`requests,window_secs`"
    /// - `RATE_LIMIT_WRITE`: Write limit as "`requests,window_secs`"
    /// - `RATE_LIMIT_SOCIAL`: Social limit as "`requests,window_secs`"
    /// - `RATE_LIMIT_READ`: Read limit as "`requests,window_secs`"
    /// - `RATE_LIMIT_WS_CONNECT`: WebSocket connect limit as "`requests,window_secs`"
    /// - `RATE_LIMIT_WS_MESSAGE`: WebSocket message limit as "`requests,window_secs`"
    /// - `RATE_LIMIT_SEARCH`: Search limit as "`requests,window_secs`"
    /// - `RATE_LIMIT_WEBHOOK_EXECUTE`: Incoming webhook execution limit as "`requests,window_secs`"
    /// - `RATE_LIMIT_FAILED_AUTH`: Failed auth as "`max_failures,block_duration_secs,window_secs`"
    pub fn from_env() -> Self {
        let vars: Vec<(String, String)> = std::env::vars()
            .filter(|(k, _)| k.starts_with("RATE_LIMIT_"))
            .collect();
        let refs: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        Self::from_env_map(&refs)
    }

    /// Builds configuration from explicit key/value pairs (see [`Self::from_env`]).
    pub(crate) fn from_env_map(vars: &[(&str, &str)]) -> Self {
        let get = |name: &str| -> Option<String> {
            vars.iter()
                .rev()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_string())
        };
        let mut config = Self::default();

        if let Some(val) = get("RATE_LIMIT_ENABLED") {
            config.enabled = val.parse().unwrap_or(true);
        }
        if let Some(val) = get("RATE_LIMIT_PREFIX") {
            config.redis_key_prefix = val;
        }
        if let Some(val) = get("RATE_LIMIT_FAIL_OPEN") {
            config.fail_open = val.parse().unwrap_or(false);
        }
        if let Some(val) = get("RATE_LIMIT_TRUSTED_PROXIES") {
            let mut nets = Vec::new();
            for entry in val.split(',').map(str::trim).filter(|e| !e.is_empty()) {
                match TrustedProxies::parse_entry(entry) {
                    Ok(n) => nets.push(n),
                    Err(e) => warn!(entry, "RATE_LIMIT_TRUSTED_PROXIES entry skipped: {e}"),
                }
            }
            config.trusted_proxies = TrustedProxies::from_nets(nets);
        }
        if let Some(val) = get("RATE_LIMIT_TRUST_PROXY") {
            if val.trim().eq_ignore_ascii_case("true") && config.trusted_proxies.is_empty() {
                warn!(
                    "RATE_LIMIT_TRUST_PROXY is deprecated and ignored: no proxy is trusted. \
                     Set RATE_LIMIT_TRUSTED_PROXIES to the CIDR(s) of your reverse proxy"
                );
            } else {
                warn!("RATE_LIMIT_TRUST_PROXY is deprecated and ignored; use RATE_LIMIT_TRUSTED_PROXIES");
            }
        }
        if let Some(val) = get("RATE_LIMIT_ALLOWLIST") {
            config.allowlist = val.split(',').map(|s| s.trim().to_string()).collect();
        }

        // Parse per-category limits (format: "requests,window_secs")
        if let Some(val) = get("RATE_LIMIT_AUTH_LOGIN") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.auth_login = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_AUTH_REGISTER") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.auth_register = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_AUTH_PASSWORD_RESET") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.auth_password_reset = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_AUTH_OTHER") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.auth_other = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_APPROVAL_LOGIN") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.approval_login = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_AUTH_FLOW") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.auth_flow = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_AUTH_REQUEST_START") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.auth_request_start = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_AUTH_PASSKEY") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.auth_passkey = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_WRITE") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.write = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_SOCIAL") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.social = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_READ") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.read = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_WS_CONNECT") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.ws_connect = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_WS_MESSAGE") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.ws_message = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_VOICE_JOIN") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.voice_join = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_SEARCH") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.search = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_WEBHOOK_EXECUTE") {
            if let Some(limit) = parse_limit_config(&val) {
                config.limits.webhook_execute = limit;
            }
        }
        if let Some(val) = get("RATE_LIMIT_FAILED_AUTH") {
            if let Some(limit) = parse_failed_auth_config(&val) {
                config.limits.failed_auth = limit;
            }
        }

        // Keep failed_auth_as_limit in sync with failed_auth
        config.limits.failed_auth_as_limit = LimitConfig {
            requests: config.limits.failed_auth.max_failures,
            window_secs: config.limits.failed_auth.window_secs,
        };

        config
    }
}

/// Parses a limit config from "`requests,window_secs`" format.
fn parse_limit_config(val: &str) -> Option<LimitConfig> {
    let parts: Vec<&str> = val.split(',').collect();
    if parts.len() == 2 {
        let requests = parts[0].trim().parse().ok()?;
        let window_secs = parts[1].trim().parse().ok()?;
        Some(LimitConfig {
            requests,
            window_secs,
        })
    } else {
        None
    }
}

/// Parses a failed auth config from "`max_failures,block_duration_secs,window_secs`" format.
fn parse_failed_auth_config(val: &str) -> Option<FailedAuthConfig> {
    let parts: Vec<&str> = val.split(',').collect();
    if parts.len() == 3 {
        let max_failures = parts[0].trim().parse().ok()?;
        let block_duration_secs = parts[1].trim().parse().ok()?;
        let window_secs = parts[2].trim().parse().ok()?;
        Some(FailedAuthConfig {
            max_failures,
            block_duration_secs,
            window_secs,
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = RateLimitConfig::default();
        assert!(config.enabled);
        assert_eq!(config.redis_key_prefix, "canis:rl");
        assert!(!config.fail_open);
        assert!(config.trusted_proxies.is_empty());
        assert!(config.allowlist.is_empty());
    }

    #[test]
    fn legacy_trust_proxy_without_cidrs_trusts_nothing() {
        let config = RateLimitConfig::from_env_map(&[("RATE_LIMIT_TRUST_PROXY", "true")]);
        assert!(config.trusted_proxies.is_empty());
    }

    #[test]
    fn trusted_proxies_env_parsed_and_invalid_entries_skipped() {
        let config = RateLimitConfig::from_env_map(&[(
            "RATE_LIMIT_TRUSTED_PROXIES",
            "10.42.0.0/16, bogus, 192.0.2.1",
        )]);
        assert!(config
            .trusted_proxies
            .contains("10.42.3.4".parse().unwrap()));
        assert!(config
            .trusted_proxies
            .contains("192.0.2.1".parse().unwrap()));
        assert!(!config.trusted_proxies.contains("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn test_default_limits() {
        let limits = RateLimits::default();
        assert_eq!(limits.auth_login.requests, 3);
        assert_eq!(limits.auth_login.window_secs, 60);
        assert_eq!(limits.auth_request_start.requests, 5);
        assert_eq!(limits.auth_request_start.window_secs, 60);
        assert_eq!(limits.read.requests, 2000);
        assert_eq!(limits.failed_auth.max_failures, 10);
        assert_eq!(limits.failed_auth.block_duration_secs, 900);
    }

    #[test]
    fn account_request_starts_have_their_own_variable() {
        let config = RateLimitConfig::from_env_map(&[("RATE_LIMIT_AUTH_REQUEST_START", "7,30")]);
        assert_eq!(config.limits.auth_request_start.requests, 7);
        assert_eq!(config.limits.auth_request_start.window_secs, 30);
        assert_eq!(config.limits.auth_flow.requests, 60);
    }

    #[test]
    fn test_parse_limit_config() {
        assert!(parse_limit_config("10,60").is_some());
        let limit = parse_limit_config("10,60").unwrap();
        assert_eq!(limit.requests, 10);
        assert_eq!(limit.window_secs, 60);

        // With whitespace
        let limit = parse_limit_config(" 20 , 120 ").unwrap();
        assert_eq!(limit.requests, 20);
        assert_eq!(limit.window_secs, 120);

        // Invalid formats
        assert!(parse_limit_config("10").is_none());
        assert!(parse_limit_config("10,60,extra").is_none());
        assert!(parse_limit_config("abc,60").is_none());
    }

    #[test]
    fn test_parse_failed_auth_config() {
        let config = parse_failed_auth_config("5,300,120").unwrap();
        assert_eq!(config.max_failures, 5);
        assert_eq!(config.block_duration_secs, 300);
        assert_eq!(config.window_secs, 120);

        // Invalid formats
        assert!(parse_failed_auth_config("5,300").is_none());
        assert!(parse_failed_auth_config("abc,300,120").is_none());
    }
}
