//! Guarantees that every machine-readable error code the server emits is
//! `UPPER_SNAKE` (`^[A-Z0-9_]+$`).
//!
//! Each error enum's variants are constructed here and rendered through
//! `IntoResponse`; the field that carries the code (`error`, or `code` for the
//! call API whose `error` field is free text) must match the pattern. Adding a
//! variant with a lower-case code makes the matching test fail.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde_json::Value;

use crate::admin::AdminError;
use crate::auth::AuthError;
use crate::chat::announcements::AnnouncementError;
use crate::chat::channel_pins::ChannelPinsError;
use crate::chat::forum::ForumError;
use crate::chat::pins::PinsError;
use crate::chat::reactions::ReactionsError;
use crate::chat::ChatError;
use crate::connectivity::ConnectivityError;
use crate::discovery::error::DiscoveryError;
use crate::favorites::FavoritesError;
use crate::governance::error::GovernanceError;
use crate::guild::categories::CategoryError;
use crate::guild::emojis::EmojiError;
use crate::guild::events::EventError;
use crate::guild::reaction_roles::ReactionRoleError;
use crate::guild::roles::RoleError;
use crate::guild::screening::ScreeningError;
use crate::guild::search::SearchError;
use crate::guild::GuildError;
use crate::incoming_webhooks::IncomingWebhookError;
use crate::moderation::filter_types::FilterError;
use crate::moderation::ModerationError;
use crate::pages::error::PagesError;
use crate::permissions::{GuildPermissions, PermissionError};
use crate::preferences::PreferencesError;
use crate::push::PushError;
use crate::ratelimit::error::RateLimitError;
use crate::ratelimit::RateLimitResult;
use crate::search::GlobalSearchError;
use crate::setup::SetupError;
use crate::social::SocialError;
use crate::voice::call_handlers::CallHandlerError;
use crate::voice::call_service::CallError;
use crate::voice::{ScreenShareError, VoiceError};
use crate::workspaces::error::WorkspaceError;
use crate::ws::handlers::OutboundSendError;

/// `true` for `^[A-Z0-9_]+$` (non-empty).
fn is_upper_snake(code: &str) -> bool {
    !code.is_empty()
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Render a response and return the string in `key` (None if absent).
async fn code_of(resp: axum::response::Response, key: &str) -> (StatusCode, Option<String>) {
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .expect("body");
    let body: Value = serde_json::from_slice(&bytes).expect("JSON error body");
    (status, body[key].as_str().map(str::to_owned))
}

async fn assert_codes<I, E>(label: &str, key: &str, errors: I)
where
    I: IntoIterator<Item = E>,
    E: IntoResponse + std::fmt::Debug,
{
    for e in errors {
        let dbg = format!("{e:?}");
        let (status, code) = code_of(e.into_response(), key).await;
        let code = code.unwrap_or_else(|| panic!("{label}::{dbg}: no string `{key}` field"));
        assert!(
            is_upper_snake(&code),
            "{label}::{dbg} ({status}) has non-UPPER_SNAKE code {code:?}"
        );
    }
}

fn db() -> sqlx::Error {
    sqlx::Error::RowNotFound
}

fn perms() -> Vec<PermissionError> {
    vec![
        PermissionError::MissingPermission(GuildPermissions::empty()),
        PermissionError::RoleHierarchy {
            actor_position: 1,
            target_position: 2,
        },
        PermissionError::CannotEscalate(GuildPermissions::empty()),
        PermissionError::CannotModerateOwner,
        PermissionError::NotGuildMember,
        PermissionError::ElevationRequired,
        PermissionError::NotSystemAdmin,
        PermissionError::DatabaseError("x".into()),
        PermissionError::NotFound,
        PermissionError::InvalidChannel,
        PermissionError::Forbidden,
    ]
}

fn s() -> String {
    "x".to_string()
}

#[test]
fn upper_snake_matcher() {
    assert!(is_upper_snake("VALIDATION_ERROR"));
    assert!(is_upper_snake("MFA2_REQUIRED"));
    assert!(!is_upper_snake("validation"));
    assert!(!is_upper_snake("Not_Found"));
    assert!(!is_upper_snake("NOT-FOUND"));
    assert!(!is_upper_snake(""));
}

#[tokio::test]
async fn admin_and_auth_codes_are_upper_snake() {
    let mut admin = vec![
        AdminError::NotAdmin,
        AdminError::ElevationRequired,
        AdminError::MfaRequired,
        AdminError::InvalidMfaCode,
        AdminError::NotFound(s()),
        AdminError::Conflict(s()),
        AdminError::OwnsGuilds(vec![(uuid::Uuid::nil(), s())]),
        AdminError::Validation(s()),
        AdminError::UnknownServer,
        AdminError::InvalidRequest(s()),
        AdminError::Database(db()),
        AdminError::Reauth(AuthError::ElevationRequired),
        AdminError::Internal(s()),
    ];
    admin.extend(perms().into_iter().map(AdminError::Permission));
    assert_codes("AdminError", "error", admin).await;

    let auth = vec![
        AuthError::InvalidCredentials,
        AuthError::UserNotFound,
        AuthError::SessionReused,
        AuthError::LastStrongAuthenticator,
        AuthError::AuthenticatorTooNew {
            allowed_at: chrono::Utc::now(),
        },
        AuthError::FullSessionRequired,
        AuthError::StepUpRequired,
        AuthError::SessionExpired,
        AuthError::PasskeysUnavailable,
        AuthError::PasskeyCeremonyInvalid,
        AuthError::PasskeyInvalid,
        AuthError::PasskeyUnknown,
        AuthError::PasskeyPending {
            ready_at: chrono::Utc::now(),
        },
        AuthError::PasskeyUserMismatch,
        AuthError::PasskeyNotDiscoverable,
        AuthError::PasskeyAlreadyRegistered,
        AuthError::PasskeyLimit,
        AuthError::PasskeyHandoffInvalid,
        AuthError::ClientOutdated,
        AuthError::PasswordRejected(crate::auth::password_policy::PasswordRejected::Breached),
        AuthError::LoginAttemptUnknown,
        AuthError::NeutralSignIn,
        AuthError::TicketInvalid,
        AuthError::RecoveryContactInvalid,
        AuthError::AccountRequestOpen,
        AuthError::NoIndependentCanceller,
        AuthError::AccountRequestCompleted,
        AuthError::CancelNotAllowed,
        AuthError::AccountRequestNotReady { state: s() },
        AuthError::RequestFactorInvalid {
            recovery_codes_left: 9,
        },
        AuthError::RepudiateNotAllowed,
        AuthError::EventAlreadyRepudiated,
        AuthError::AdminTargetIsAdmin,
        AuthError::EnrollmentTargetSelf,
        AuthError::TotpUnavailable,
        AuthError::LoginAttemptNotReady,
        AuthError::LoginAttemptEnded { state: s() },
        AuthError::NotFound(s()),
        AuthError::Forbidden,
        AuthError::UserAlreadyExists,
        AuthError::EmailTaken,
        AuthError::InvalidToken,
        AuthError::TokenExpired,
        AuthError::MissingAuthHeader,
        AuthError::InvalidAuthHeader,
        AuthError::MfaRequired,
        AuthError::InvalidMfaCode,
        AuthError::EmailNotConfigured,
        AuthError::Validation(s()),
        AuthError::PasswordHash,
        AuthError::Database(db()),
        AuthError::Jwt(jsonwebtoken::errors::ErrorKind::InvalidToken.into()),
        AuthError::OidcProviderNotFound,
        AuthError::OidcNotConfigured,
        AuthError::OidcStateMismatch,
        AuthError::OidcCodeExchangeFailed(s()),
        AuthError::OidcClientOutdated,
        AuthError::OidcHandoffInvalid,
        AuthError::OidcLinkInvalid,
        AuthError::IdentityAlreadyLinked,
        AuthError::RegistrationDisabled,
        AuthError::SetupCodeRequired,
        AuthError::AuthMethodDisabled,
        AuthError::PasswordChangeRequired,
        AuthError::AccountBanned,
        AuthError::NotAdmin,
        AuthError::ElevationRequired,
        AuthError::CannotUnlinkLastIdentity,
        AuthError::ServiceUnavailable,
        AuthError::Busy,
        AuthError::MfaCodeRequired,
        AuthError::ReauthUnavailable,
        AuthError::ReauthOidcRequired,
        AuthError::ReauthProviderUnavailable,
        AuthError::TooManyAttempts { retry_after: 1 },
        AuthError::Internal(s()),
    ];
    assert_codes("AuthError", "error", auth).await;
}

/// The codes a provider flow hands back to the app or the browser page.
#[test]
fn provider_flow_codes_are_upper_snake() {
    use crate::auth::login::FLOW_FAILURE_CODES;
    assert!(FLOW_FAILURE_CODES.contains(&"OIDC_ACCOUNT_NOT_FOUND"));
    for code in FLOW_FAILURE_CODES {
        assert!(is_upper_snake(code), "{code:?}");
    }
}

#[tokio::test]
async fn chat_codes_are_upper_snake() {
    let mut chat = vec![
        ChatError::ChannelNotFound,
        ChatError::Forbidden,
        ChatError::ChannelReadOnly,
        ChatError::PasswordChangeRequired,
        ChatError::SessionEnded,
        ChatError::ServiceUnavailable,
        ChatError::Validation(s()),
        ChatError::LimitExceeded(s()),
        ChatError::FeatureDisabled,
        ChatError::MessageNotFound,
        ChatError::Blocked,
        ChatError::ContentFiltered,
        ChatError::StorageNotConfigured,
        ChatError::FileNotFound,
        ChatError::FileTooLarge { max_size: 1 },
        ChatError::InvalidMimeType { mime_type: s() },
        ChatError::NoFile,
        ChatError::TooManyAttachments { max: 10 },
        ChatError::InvalidFilename,
        ChatError::Storage(s()),
        ChatError::RoleNotFound,
        ChatError::NotMember,
        ChatError::BotNotAllowedInChannel,
        ChatError::InvalidQuery(s()),
        ChatError::Database(db()),
    ];
    chat.extend(perms().into_iter().map(ChatError::Permission));
    assert_codes("ChatError", "error", chat).await;

    assert_codes(
        "PinsError",
        "error",
        [
            PinsError::NotFound,
            PinsError::LimitExceeded,
            PinsError::ContentTooLong,
            PinsError::TitleTooLong,
            PinsError::Database(db()),
        ],
    )
    .await;
    assert_codes(
        "ReactionsError",
        "error",
        [
            ReactionsError::MessageNotFound,
            ReactionsError::ChannelNotFound,
            ReactionsError::InvalidEmoji,
            ReactionsError::Forbidden,
            ReactionsError::ChannelReadOnly,
            ReactionsError::Database(db()),
        ],
    )
    .await;
    assert_codes(
        "ChannelPinsError",
        "error",
        [
            ChannelPinsError::MessageNotFound,
            ChannelPinsError::ChannelNotFound,
            ChannelPinsError::NotGuildChannel,
            ChannelPinsError::PinLimitReached,
            ChannelPinsError::Forbidden,
            ChannelPinsError::ChannelReadOnly,
            ChannelPinsError::FeatureDisabled,
            ChannelPinsError::Database(db()),
        ],
    )
    .await;

    let mut ann = vec![
        AnnouncementError::ChannelNotFound,
        AnnouncementError::NotAnnouncement,
        AnnouncementError::AlreadyFollowing,
        AnnouncementError::FollowNotFound,
        AnnouncementError::SourceForbidden,
        AnnouncementError::FeatureDisabled,
        AnnouncementError::Database(db()),
    ];
    ann.extend(perms().into_iter().map(AnnouncementError::Permission));
    assert_codes("AnnouncementError", "error", ann).await;

    let mut forum = vec![
        ForumError::NotForum,
        ForumError::ChannelNotFound,
        ForumError::PostNotFound,
        ForumError::TagNotFound,
        ForumError::NotMember,
        ForumError::Validation(s()),
        ForumError::Database(db()),
    ];
    forum.extend(perms().into_iter().map(ForumError::Permission));
    assert_codes("ForumError", "error", forum).await;
}

#[tokio::test]
async fn guild_codes_are_upper_snake() {
    let mut guild = vec![
        GuildError::NotFound,
        GuildError::Forbidden,
        GuildError::ForbiddenMsg(s()),
        GuildError::Validation(s()),
        GuildError::LimitExceeded(s()),
        GuildError::Database(db()),
        GuildError::Internal(s()),
    ];
    guild.extend(perms().into_iter().map(GuildError::Permission));
    assert_codes("GuildError", "error", guild).await;

    let mut cat = vec![
        CategoryError::NotFound,
        CategoryError::NotMember,
        CategoryError::Validation(s()),
        CategoryError::Database(db()),
    ];
    cat.extend(perms().into_iter().map(CategoryError::Permission));
    assert_codes("CategoryError", "error", cat).await;

    let mut role = vec![
        RoleError::NotFound,
        RoleError::NotMember,
        RoleError::Validation(s()),
        RoleError::LimitExceeded(s()),
        RoleError::Database(db()),
    ];
    role.extend(perms().into_iter().map(RoleError::Permission));
    assert_codes("RoleError", "error", role).await;

    assert_codes(
        "EmojiError",
        "error",
        [
            EmojiError::GuildNotFound,
            EmojiError::EmojiNotFound,
            EmojiError::Forbidden,
            EmojiError::InvalidFilename,
            EmojiError::FileTooLarge { max_size: 1 },
            EmojiError::InvalidFileType,
            EmojiError::NoFile,
            EmojiError::StorageNotConfigured,
            EmojiError::Storage(s()),
            EmojiError::Validation(s()),
            EmojiError::LimitExceeded(s()),
            EmojiError::Database(db()),
        ],
    )
    .await;

    let mut ev = vec![
        EventError::NotFound,
        EventError::NotMember,
        EventError::StartInPast,
        EventError::EndBeforeStart,
        EventError::InvalidRsvp,
        EventError::Validation(s()),
        EventError::Database(db()),
    ];
    ev.extend(perms().into_iter().map(EventError::Permission));
    assert_codes("EventError", "error", ev).await;

    let mut rr = vec![
        ReactionRoleError::NotFound,
        ReactionRoleError::NotMember,
        ReactionRoleError::RoleNotFound,
        ReactionRoleError::MessageNotFound,
        ReactionRoleError::ChannelNotFound,
        ReactionRoleError::RoleNotSelfAssignable,
        ReactionRoleError::DefaultRoleNotBindable,
        ReactionRoleError::DuplicateBinding,
        ReactionRoleError::Validation(s()),
        ReactionRoleError::Database(db()),
    ];
    rr.extend(perms().into_iter().map(ReactionRoleError::Permission));
    assert_codes("ReactionRoleError", "error", rr).await;

    let mut scr = vec![
        ScreeningError::NotMember,
        ScreeningError::NotEnabled,
        ScreeningError::NotPending,
        ScreeningError::Validation(s()),
        ScreeningError::Database(db()),
    ];
    scr.extend(perms().into_iter().map(ScreeningError::Permission));
    assert_codes("ScreeningError", "error", scr).await;

    assert_codes(
        "SearchError",
        "error",
        [
            SearchError::GuildNotFound,
            SearchError::NotMember,
            SearchError::InvalidQuery(s()),
            SearchError::Database(db()),
        ],
    )
    .await;
    assert_codes(
        "GlobalSearchError",
        "error",
        [
            GlobalSearchError::InvalidQuery(s()),
            GlobalSearchError::Forbidden,
            GlobalSearchError::Database(db()),
        ],
    )
    .await;
}

#[tokio::test]
async fn platform_codes_are_upper_snake() {
    {
        use crate::approvals::error::ApprovalError as E;
        assert_codes(
            "ApprovalError",
            "error",
            [
                E::NotFound,
                E::State,
                E::Expired,
                E::SignatureInvalid,
                E::NotAllowed,
                E::KeyDeviceRequired,
                E::KeyDeviceUnknown,
                E::KeyDevicePending { ready_at: None },
                E::KeyDeviceRevoked,
                E::EnrollmentTokenInvalid,
                E::EnrollmentAlreadyClaimed,
                E::EnrollCodeWrong { tries_left: 2 },
                E::EnrollmentFailed,
                E::EnrollmentState,
                E::EnrollmentLimit,
                E::EnrollmentDeviceInUse,
                E::DeviceUnsuitable {
                    reason: "attestation_missing",
                },
                E::AccountBanned,
                E::LoginCodeStale,
                E::LoginAttemptClaimed,
                E::LoginAttemptOtherAccount,
                E::ResponseMismatch,
                E::Validation(s()),
                E::Unavailable,
                E::Database(db()),
            ],
        )
        .await;
    }
    assert_codes(
        "SecurityEventsError",
        "error",
        [
            crate::security_events::handlers::SecurityEventsError::Validation(s()),
            crate::security_events::handlers::SecurityEventsError::Database(db()),
        ],
    )
    .await;
    assert_codes(
        "FavoritesError",
        "error",
        [
            FavoritesError::ChannelNotFound,
            FavoritesError::InvalidChannel,
            FavoritesError::LimitExceeded,
            FavoritesError::AlreadyFavorited,
            FavoritesError::NotFavorited,
            FavoritesError::InvalidChannels,
            FavoritesError::InvalidGuilds,
            FavoritesError::Database(db()),
        ],
    )
    .await;
    assert_codes(
        "ConnectivityError",
        "error",
        [
            ConnectivityError::SessionNotFound,
            ConnectivityError::Database(db()),
        ],
    )
    .await;
    assert_codes(
        "DiscoveryError",
        "error",
        [
            DiscoveryError::Disabled,
            DiscoveryError::NotFound,
            DiscoveryError::Forbidden(s()),
            DiscoveryError::Validation(s()),
            DiscoveryError::LimitExceeded(s()),
            DiscoveryError::Database(db()),
        ],
    )
    .await;
    assert_codes(
        "ModerationError",
        "error",
        [
            ModerationError::Database(db()),
            ModerationError::NotFound,
            ModerationError::Validation(s()),
            ModerationError::RateLimited,
            ModerationError::Duplicate,
        ],
    )
    .await;
    assert_codes(
        "FilterError",
        "error",
        [
            FilterError::NotFound,
            FilterError::Forbidden,
            FilterError::Validation(s()),
            FilterError::Database(db()),
        ],
    )
    .await;
    assert_codes(
        "PreferencesError",
        "error",
        [
            PreferencesError::Database(db()),
            PreferencesError::Validation(s()),
        ],
    )
    .await;
    assert_codes(
        "PushError",
        "error",
        [
            PushError::NotFound,
            PushError::Validation(s()),
            PushError::ProviderUnavailable,
            PushError::Auth(crate::auth::AuthError::FullSessionRequired),
            PushError::Database(db()),
        ],
    )
    .await;
    assert_codes(
        "SetupError",
        "error",
        [
            SetupError::SetupAlreadyComplete,
            SetupError::Unauthorized,
            SetupError::FullSessionRequired,
            SetupError::Validation(s()),
            SetupError::Database(db()),
        ],
    )
    .await;
    assert_codes(
        "SocialError",
        "error",
        [
            SocialError::Database(db()),
            SocialError::UserNotFound,
            SocialError::SelfFriendRequest,
            SocialError::AlreadyExists,
            SocialError::Blocked,
            SocialError::FriendshipNotFound,
            SocialError::Unauthorized,
            SocialError::Validation(s()),
        ],
    )
    .await;
    assert_codes(
        "WorkspaceError",
        "error",
        [
            WorkspaceError::NotFound,
            WorkspaceError::EntryNotFound,
            WorkspaceError::WorkspaceLimitExceeded,
            WorkspaceError::EntryLimitExceeded,
            WorkspaceError::Validation(s()),
            WorkspaceError::ChannelNotFound,
            WorkspaceError::DuplicateEntry,
            WorkspaceError::InvalidEntries,
            WorkspaceError::InvalidWorkspaces,
            WorkspaceError::Database(db()),
        ],
    )
    .await;
    assert_codes(
        "GovernanceError",
        "error",
        [
            GovernanceError::ExportNotFound,
            GovernanceError::ExportAlreadyPending,
            GovernanceError::ExportExpired,
            GovernanceError::DeletionAlreadyScheduled,
            GovernanceError::NoDeletionPending,
            GovernanceError::PasswordInvalid,
            GovernanceError::OwnsGuilds(s()),
            GovernanceError::OidcPasswordNotSupported,
            GovernanceError::StorageNotConfigured,
            GovernanceError::Validation(s()),
            GovernanceError::Database(db()),
            GovernanceError::ServiceUnavailable,
            GovernanceError::Internal(s()),
        ],
    )
    .await;

    let mut pages = vec![
        PagesError::NotFound,
        PagesError::RevisionNotFound,
        PagesError::CategoryNotFound,
        PagesError::Forbidden,
        PagesError::NotGuildMember,
        PagesError::AdminRequired,
        PagesError::Validation(s()),
        PagesError::SlugConflict(s()),
        PagesError::LimitExceeded(s()),
        PagesError::CategoryConflict(s()),
        PagesError::InvalidReorder(s()),
        PagesError::NotPlatformPage,
        PagesError::NotGuildPage,
        PagesError::CorruptRevision(s()),
        PagesError::Database(db()),
        PagesError::Internal(s()),
    ];
    pages.extend(perms().into_iter().map(PagesError::Permission));
    assert_codes("PagesError", "error", pages).await;

    // The Discord-shaped webhook 429 has no `error` field by design; its
    // numeric `code` is Discord's, not ours.
    let mut hooks = vec![
        IncomingWebhookError::Database(db()),
        IncomingWebhookError::UnknownWebhook,
        IncomingWebhookError::InvalidToken,
        IncomingWebhookError::UnknownMessage,
        IncomingWebhookError::UnknownChannel,
        IncomingWebhookError::EmptyMessage,
        IncomingWebhookError::Validation(s()),
        IncomingWebhookError::ThreadRequired,
        IncomingWebhookError::ThreadLocked,
        IncomingWebhookError::ContentFiltered,
        IncomingWebhookError::MaxWebhooksReached,
        IncomingWebhookError::FeatureDisabled,
    ];
    hooks.extend(perms().into_iter().map(IncomingWebhookError::Permission));
    assert_codes("IncomingWebhookError", "error", hooks).await;
}

#[tokio::test]
async fn rate_limit_voice_and_call_codes_are_upper_snake() {
    assert_codes(
        "RateLimitError",
        "error",
        [
            RateLimitError::RedisUnavailable,
            RateLimitError::LimitExceeded(RateLimitResult {
                allowed: false,
                limit: 1,
                remaining: 0,
                reset_at: 0,
                retry_after: 1,
            }),
            RateLimitError::TooManyAttempts(RateLimitResult {
                allowed: false,
                limit: 1,
                remaining: 0,
                reset_at: 0,
                retry_after: 1,
            }),
            RateLimitError::IpBlocked { retry_after: 1 },
        ],
    )
    .await;

    assert_codes(
        "VoiceError",
        "error",
        [
            VoiceError::RoomNotFound(uuid::Uuid::nil()),
            VoiceError::ParticipantNotFound(uuid::Uuid::nil()),
            VoiceError::WebRtc(s()),
            VoiceError::Signaling(s()),
            VoiceError::DuplicateStreamId,
            VoiceError::IceConnectionFailed,
            VoiceError::ChannelFull {
                max_participants: 1,
            },
            VoiceError::Unauthorized,
            VoiceError::ChannelNotFound(uuid::Uuid::nil()),
            VoiceError::AlreadyJoined,
            VoiceError::NotInChannel,
            VoiceError::RateLimited("x"),
            VoiceError::Internal(s()),
            VoiceError::Database(db()),
            VoiceError::Outbound(OutboundSendError::Closed),
            VoiceError::ScreenShareForbidden,
            VoiceError::ScreenShareLimit("x"),
            VoiceError::VideoSourceUnannounced,
            VoiceError::AudioSourceUnannounced,
            VoiceError::JoinRefused,
        ],
    )
    .await;

    // Not an HTTP response any more (the REST routes are gone); its codes
    // still travel in serialized payloads.
    for e in [
        ScreenShareError::NoPermission,
        ScreenShareError::LimitReached,
        ScreenShareError::NotInChannel,
        ScreenShareError::QualityNotAllowed,
        ScreenShareError::RenegotiationFailed,
        ScreenShareError::InternalError,
        ScreenShareError::InvalidSourceLabel,
        ScreenShareError::AlreadySharing,
    ] {
        let code = e.code();
        assert!(
            !code.is_empty()
                && code
                    .chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'),
            "ScreenShareError code {code:?} is not UPPER_SNAKE"
        );
    }

    // The call API carries its machine code in `code`; `error` is free text.
    assert_codes(
        "CallError",
        "code",
        [
            CallError::CallNotFound,
            CallError::CallAlreadyExists,
            CallError::Contention,
            CallError::Redis(s()),
            CallError::InvalidEvent(s()),
            CallError::StateTransition(s()),
            CallError::Serialization(s()),
            CallError::Internal(s()),
        ],
    )
    .await;
    assert_codes(
        "CallHandlerError",
        "code",
        [
            CallHandlerError::Call(CallError::CallNotFound),
            CallHandlerError::NotFound,
            CallHandlerError::Forbidden,
            CallHandlerError::Blocked,
            CallHandlerError::Database(s()),
        ],
    )
    .await;
}

/// Literals that match the scan but are human-readable text, not codes: the
/// call API's `error` field is free text (its code is in `code`).
const NON_CODE_ALLOWLIST: &[&str] = &[
    "DM channel not found",
    "Not a participant of this DM",
    "Cannot call this user",
    "Internal server error",
];

fn rust_sources(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("read src dir") {
        let path = entry.expect("dir entry").path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs")
            && !path.ends_with("error_code_tests.rs")
        {
            out.push(path);
        }
    }
}

/// Lower-case code literals found in `src`, as `file: literal` strings.
fn lowercase_code_literals(src: &str) -> Vec<String> {
    use regex::Regex;
    // JSON-ish bodies (also multi-line): any lower-case letter is a violation.
    let json_key = Regex::new(r#""(?:error|code)"\s*:\s*"([^"]*[a-z][^"]*)""#).unwrap();
    // Struct/event fields and helper calls: `code: "x"`, `error: "x"`, `send_err("x"`.
    let field = Regex::new(r#"(?:\b(?:code|error):\s*|send_err\(\s*)"([^"]*[a-z][^"]*)""#).unwrap();
    // Plain-text tuple responses: only code-looking tokens (`snake_case`) count,
    // human messages ("File not found") are fine.
    let tuple = Regex::new(r#"StatusCode::[A-Z_]+,\s*"([a-z][a-z0-9_]*)""#).unwrap();
    let mut found = Vec::new();
    for re in [&json_key, &field, &tuple] {
        for c in re.captures_iter(src) {
            found.push(c[1].to_string());
        }
    }
    found
}

/// No source file may hand out a lower-case machine code: JSON `error`/`code`
/// bodies, `code:`/`error:` fields (WS `error` and `voice_error` events, call
/// API), `send_err(..)` and `(StatusCode, "code")` tuples, across all of `src`.
#[test]
fn source_has_no_lowercase_error_codes() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    rust_sources(&root, &mut files);
    assert!(files.len() > 100, "expected to scan the server sources");
    let mut violations = Vec::new();
    for f in &files {
        let src = std::fs::read_to_string(f).expect("read source");
        for lit in lowercase_code_literals(&src) {
            if !NON_CODE_ALLOWLIST.contains(&lit.as_str()) {
                violations.push(format!("{}: {lit:?}", f.display()));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "lower-case codes:\n{}",
        violations.join("\n")
    );
}

#[test]
fn source_scan_detects_lowercase_codes() {
    let planted = r#"
        json!({"error": "not_admin", "message": "x"})
        json!({
            "error":
                "mixed_Case",
        })
        ServerEvent::Error { code: "voice_error".to_string(), message: m }
        send_err("rate_limited", "m")
        (StatusCode::NOT_FOUND, "call_not_found")
    "#;
    assert_eq!(lowercase_code_literals(planted).len(), 5);
    let ok = r#"json!({"error": "NOT_ADMIN"}) (StatusCode::NOT_FOUND, "File not found") code: 4"#;
    assert!(lowercase_code_literals(ok).is_empty());
}

/// Internal and storage failures never put their detail (storage, database
/// or library error text) into the response body.
#[tokio::test]
async fn internal_detail_stays_out_of_responses() {
    const DETAIL: &str = "S3 upload failed: dispatch failure at 10.0.0.5";
    let responses = vec![
        (
            "GuildError",
            GuildError::Internal(DETAIL.into()).into_response(),
        ),
        (
            "AdminError",
            AdminError::Internal(DETAIL.into()).into_response(),
        ),
        (
            "PagesError",
            PagesError::Internal(DETAIL.into()).into_response(),
        ),
        (
            "EmojiError",
            EmojiError::Storage(DETAIL.into()).into_response(),
        ),
        (
            "ChatError",
            ChatError::Storage(DETAIL.into()).into_response(),
        ),
    ];
    for (name, resp) in responses {
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR, "{name}");
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8_lossy(&bytes);
        assert!(!body.contains("S3"), "{name} leaks detail: {body}");
        assert!(!body.contains("10.0.0.5"), "{name} leaks detail: {body}");
    }
}
