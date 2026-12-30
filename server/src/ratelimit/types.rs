//! Rate limiting types.

use serde::Serialize;

/// Categories for rate limiting with different thresholds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RateLimitCategory {
    /// Login attempts
    AuthLogin,
    /// Bot gateway sign-ins per IP: the login's limits, its own bucket.
    BotGateway,
    /// Registration attempts
    AuthRegister,
    /// Password reset requests
    AuthPasswordReset,
    /// Other auth operations (token refresh, etc.)
    AuthOther,
    /// `/api/approvals/*` per user (C26 `login` limit class).
    ApprovalLogin,
    /// Public enrolment and device-key sign-in routes per IP (never IP-blocked).
    AuthFlow,
    /// The start of an account request (`POST /auth/account-requests`) per
    /// IP; the routes of a started request stay on `AuthFlow`.
    AuthRequestStart,
    /// Public passkey endpoints (ceremonies, desktop flows, redemption) per
    /// IP, and passkey routes per user; never feeds or checks the
    /// failed-login IP block (B.5).
    AuthPasskey,
    /// Write operations (create/update/delete)
    Write,
    /// Social operations (friend requests, invites)
    Social,
    /// Read operations (fetch data)
    Read,
    /// WebSocket connection attempts
    WsConnect,
    /// WebSocket message rate
    WsMessage,
    /// Failed authentication tracking (for IP blocking)
    FailedAuth,
    /// Voice channel join attempts
    VoiceJoin,
    /// Search operations
    Search,
    /// Data governance operations (export, deletion)
    DataGovernance,
    /// Incoming webhook execution (per-webhook-id)
    WebhookExecute,
}

impl RateLimitCategory {
    /// Returns the string identifier for this category (used in Redis keys).
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::AuthLogin => "auth_login",
            Self::BotGateway => "bot_gateway",
            Self::AuthRegister => "auth_register",
            Self::AuthPasswordReset => "auth_pwd_reset",
            Self::AuthOther => "auth_other",
            Self::ApprovalLogin => "approval_login",
            Self::AuthFlow => "auth_flow",
            Self::AuthRequestStart => "auth_request_start",
            Self::AuthPasskey => "auth_passkey",
            Self::Write => "write",
            Self::Social => "social",
            Self::Read => "read",
            Self::WsConnect => "ws_connect",
            Self::WsMessage => "ws_message",
            Self::FailedAuth => "failed_auth",
            Self::VoiceJoin => "voice_join",
            Self::Search => "search",
            Self::DataGovernance => "data_governance",
            Self::WebhookExecute => "webhook_execute",
        }
    }

    /// Whether this is an authentication limit (login, registration, password
    /// reset, token refresh / OIDC, failed-login IP blocking).
    ///
    /// While Valkey is unavailable these fail closed (503) unless
    /// `RATE_LIMIT_FAIL_OPEN=true`; every other category fails open.
    pub const fn is_auth(&self) -> bool {
        matches!(
            self,
            Self::AuthLogin
                | Self::BotGateway
                | Self::AuthRegister
                | Self::AuthPasswordReset
                | Self::AuthOther
                | Self::ApprovalLogin
                | Self::AuthFlow
                | Self::AuthRequestStart
                | Self::AuthPasskey
                | Self::FailedAuth
        )
    }

    /// The v1.0 sign-in categories (contract "Errors": 429 `TOO_MANY_ATTEMPTS`).
    #[must_use]
    pub const fn is_sign_in_flow(&self) -> bool {
        matches!(
            self,
            Self::ApprovalLogin | Self::AuthFlow | Self::AuthRequestStart | Self::AuthPasskey
        )
    }

    /// Returns all categories except `FailedAuth` (which is handled separately).
    pub const fn all() -> &'static [Self] {
        &[
            Self::AuthLogin,
            Self::BotGateway,
            Self::AuthRegister,
            Self::AuthPasswordReset,
            Self::AuthOther,
            Self::ApprovalLogin,
            Self::AuthFlow,
            Self::AuthRequestStart,
            Self::AuthPasskey,
            Self::Write,
            Self::Social,
            Self::Read,
            Self::WsConnect,
            Self::WsMessage,
            Self::VoiceJoin,
            Self::Search,
            Self::DataGovernance,
            Self::WebhookExecute,
        ]
    }
}

#[cfg(test)]
mod outage_policy_tests {
    use super::RateLimitCategory;

    #[test]
    fn only_auth_categories_are_auth_limits() {
        for category in [
            RateLimitCategory::AuthLogin,
            RateLimitCategory::BotGateway,
            RateLimitCategory::AuthRegister,
            RateLimitCategory::AuthPasswordReset,
            RateLimitCategory::AuthOther,
            RateLimitCategory::ApprovalLogin,
            RateLimitCategory::AuthFlow,
            RateLimitCategory::AuthRequestStart,
            RateLimitCategory::AuthPasskey,
            RateLimitCategory::FailedAuth,
        ] {
            assert!(category.is_auth(), "{category:?}");
        }
        for category in [
            RateLimitCategory::Write,
            RateLimitCategory::Social,
            RateLimitCategory::Read,
            RateLimitCategory::WsConnect,
            RateLimitCategory::WsMessage,
            RateLimitCategory::VoiceJoin,
            RateLimitCategory::Search,
            RateLimitCategory::DataGovernance,
            RateLimitCategory::WebhookExecute,
        ] {
            assert!(!category.is_auth(), "{category:?}");
        }
    }
}

/// Result of a rate limit check.
#[derive(Debug, Clone)]
pub struct RateLimitResult {
    /// Whether the request is allowed
    pub allowed: bool,
    /// Maximum requests allowed in the window
    pub limit: u32,
    /// Remaining requests in the current window
    pub remaining: u32,
    /// Unix timestamp when the window resets
    pub reset_at: u64,
    /// Seconds to wait before retrying (0 if allowed)
    pub retry_after: u64,
}

/// Information about a blocked IP address.
#[derive(Debug, Clone, Serialize)]
pub struct BlockedIpInfo {
    /// The blocked IP address (normalized)
    pub ip: String,
    /// Number of failed authentication attempts
    pub failed_attempts: u32,
    /// Unix timestamp when the block expires
    pub blocked_until: u64,
}

/// Normalized IP address stored in request extensions.
///
/// IPv4 addresses are stored as-is.
/// IPv6 addresses are normalized to /64 prefix for rate limiting.
#[derive(Debug, Clone)]
pub struct NormalizedIp(pub String);
