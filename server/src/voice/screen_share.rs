//! Screen sharing data types and state.

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use fred::clients::Client;
use fred::interfaces::{KeysInterface, LuaInterface};
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tracing::{error, warn};
use uuid::Uuid;

use super::Quality;

/// Maximum length for `source_label` field
const MAX_SOURCE_LABEL_LENGTH: usize = 255;

/// Validate a source label string.
/// Returns an error if the label is too long or contains invalid characters.
pub fn validate_source_label(label: &str) -> Result<(), ScreenShareError> {
    if label.len() > MAX_SOURCE_LABEL_LENGTH {
        return Err(ScreenShareError::InvalidSourceLabel);
    }

    // Allow alphanumeric, whitespace, and common punctuation
    for ch in label.chars() {
        if !ch.is_alphanumeric() && !ch.is_whitespace() && !"()-_.,:;'\"!?#@&+".contains(ch) {
            return Err(ScreenShareError::InvalidSourceLabel);
        }
    }

    Ok(())
}

/// Information about an active screen share session.
#[derive(Clone, Debug, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ScreenShareInfo {
    /// Unique identifier for this screen share stream
    pub stream_id: Uuid,
    /// User who is sharing
    pub user_id: Uuid,
    /// Username for display
    pub username: String,
    /// Label of shared source (e.g., "Display 1", "Firefox")
    pub source_label: String,
    /// Whether screen audio is included
    pub has_audio: bool,
    /// Current quality tier
    pub quality: Quality,
    /// When the screen share session started
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// The voice seat (peer session) the share belongs to. Server-side
    /// only: a seat changes or removes only its own shares.
    #[serde(skip)]
    pub owner: Uuid,
}

impl ScreenShareInfo {
    /// Create a new [`ScreenShareInfo`].
    pub fn new(
        stream_id: Uuid,
        user_id: Uuid,
        username: String,
        source_label: String,
        has_audio: bool,
        quality: Quality,
    ) -> Self {
        Self {
            stream_id,
            user_id,
            username,
            source_label,
            has_audio,
            quality,
            started_at: chrono::Utc::now(),
            owner: Uuid::nil(),
        }
    }
}

/// Screen share error reasons.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ScreenShareError {
    /// User doesn't have `SCREEN_SHARE` permission
    NoPermission,
    /// Channel screen share limit reached
    LimitReached,
    /// User not in the voice channel
    NotInChannel,
    /// Premium quality requested but user lacks `PREMIUM_VIDEO`
    QualityNotAllowed,
    /// WebRTC renegotiation failed
    RenegotiationFailed,
    /// Internal server error (e.g., Redis failure)
    InternalError,
    /// Source label is invalid (too long or contains invalid characters)
    InvalidSourceLabel,
    /// User already has an active screen share
    AlreadySharing,
}

impl ScreenShareError {
    /// Machine-readable error code (the serialized, upper-case form).
    pub const fn code(&self) -> &'static str {
        match self {
            Self::NoPermission => "NO_PERMISSION",
            Self::LimitReached => "LIMIT_REACHED",
            Self::NotInChannel => "NOT_IN_CHANNEL",
            Self::QualityNotAllowed => "QUALITY_NOT_ALLOWED",
            Self::RenegotiationFailed => "RENEGOTIATION_FAILED",
            Self::InternalError => "INTERNAL_ERROR",
            Self::InvalidSourceLabel => "INVALID_SOURCE_LABEL",
            Self::AlreadySharing => "ALREADY_SHARING",
        }
    }
}

/// Embedded Lua script for atomic screen share limit management.
const SCREEN_SHARE_LIMIT_SCRIPT: &str = include_str!("screen_share_limit.lua");

/// Name of one room's share counter in the store: the channel plus a value
/// made when the room is created, so a room that is gone (and its late
/// calls) never changes a newer room's count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShareCounter(String);

impl ShareCounter {
    /// The counter of a new room of `channel_id`.
    #[must_use]
    pub fn for_new_room(channel_id: Uuid) -> Self {
        Self(format!("{channel_id}:{}", Uuid::new_v4()))
    }
}

impl std::fmt::Display for ShareCounter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Atomic screen share limit manager backed by a Redis Lua script.
///
/// Provides `check()`, `start()`, and `stop()` operations that are each
/// executed as a single atomic Redis command (via EVALSHA).
#[derive(Clone)]
pub struct ScreenShareLimiter {
    redis: Client,
    script_sha: Arc<RwLock<String>>,
    /// Prefix of the counter keys (`{prefix}{counter}`, `counter` being a
    /// room's [`crate::voice::sfu::Room::share_counter`]).
    key_prefix: Arc<str>,
}

/// Prefix of the slot counters (one per room) in Valkey.
pub const SCREEN_SHARE_KEY_PREFIX: &str = "screenshare:limit:";

/// Keys deleted per `DEL` when clearing counters.
const CLEAR_BATCH: usize = 100;

impl ScreenShareLimiter {
    /// Create a new limiter. Call [`init`] before use to load the script.
    pub fn new(redis: Client) -> Self {
        Self::with_key_prefix(redis, SCREEN_SHARE_KEY_PREFIX)
    }

    /// A limiter whose counters live under `prefix` instead of
    /// [`SCREEN_SHARE_KEY_PREFIX`] (tests isolate their counters this way).
    #[doc(hidden)]
    pub fn with_key_prefix(redis: Client, prefix: impl Into<String>) -> Self {
        Self {
            redis,
            script_sha: Arc::new(RwLock::new(String::new())),
            key_prefix: Arc::from(prefix.into()),
        }
    }

    /// Delete every slot counter (all channels). Returns how many were
    /// deleted.
    ///
    /// Run at startup: the server is a single node and its voice rooms live
    /// in memory, so after a restart no share is running and any counter left
    /// by the previous process is stale. Uses `SCAN`, never `KEYS`.
    pub async fn clear_all(&self) -> Result<usize, fred::error::Error> {
        use futures::TryStreamExt;

        let pattern = format!("{}*", self.key_prefix);
        let keys: Vec<fred::types::Key> = self
            .redis
            .scan_buffered(pattern, Some(CLEAR_BATCH as u32), None)
            .try_collect()
            .await?;
        let mut deleted = 0;
        for batch in keys.chunks(CLEAR_BATCH) {
            let n: i64 = self.redis.del(batch.to_vec()).await?;
            deleted += usize::try_from(n).unwrap_or(0);
        }
        Ok(deleted)
    }

    /// Load the Lua script into Redis. Must be called at startup.
    pub async fn init(&mut self) -> Result<(), fred::error::Error> {
        let sha: String = self.redis.script_load(SCREEN_SHARE_LIMIT_SCRIPT).await?;
        tracing::info!(sha = %sha, "Screen share limit script loaded");
        *self.script_sha.write().await = sha;
        Ok(())
    }

    /// Reload script on NOSCRIPT error.
    async fn reload_script(&self) -> Result<String, fred::error::Error> {
        let sha: String = self.redis.script_load(SCREEN_SHARE_LIMIT_SCRIPT).await?;
        *self.script_sha.write().await = sha.clone();
        Ok(sha)
    }

    /// Run the Lua script with retry on NOSCRIPT.
    async fn run_script(
        &self,
        counter: &ShareCounter,
        max_shares: u32,
        op: &str,
    ) -> Result<(bool, i64), ScreenShareError> {
        self.run_script_with_extra(counter, max_shares, op, &[])
            .await
    }

    /// Run the Lua script with optional extra ARGV arguments and retry on NOSCRIPT.
    async fn run_script_with_extra(
        &self,
        counter: &ShareCounter,
        max_shares: u32,
        op: &str,
        extra_args: &[String],
    ) -> Result<(bool, i64), ScreenShareError> {
        let key = format!("{}{counter}", self.key_prefix);
        let sha = self.script_sha.read().await.clone();
        let mut args: Vec<String> = vec![max_shares.to_string(), op.to_string()];
        args.extend_from_slice(extra_args);

        match self
            .redis
            .evalsha::<Vec<i64>, _, _, _>(&sha, vec![key.as_str()], args.clone())
            .await
        {
            Ok(result) => Self::parse_result(&result),
            Err(e) if e.to_string().contains("NOSCRIPT") => {
                warn!(
                    counter = %counter,
                    "NOSCRIPT error, reloading screen share limit script"
                );
                let new_sha = self.reload_script().await.map_err(|e| {
                    error!(error = %e, "Failed to reload screen share limit script");
                    ScreenShareError::InternalError
                })?;
                let result = self
                    .redis
                    .evalsha::<Vec<i64>, _, _, _>(&new_sha, vec![key.as_str()], args)
                    .await
                    .map_err(|e| {
                        error!(
                            counter = %counter,
                            error = %e,
                            "EVALSHA failed after reload"
                        );
                        ScreenShareError::InternalError
                    })?;
                Self::parse_result(&result)
            }
            Err(e) => {
                error!(
                    counter = %counter,
                    error = %e,
                    "Redis EVALSHA failed"
                );
                Err(ScreenShareError::InternalError)
            }
        }
    }

    fn parse_result(result: &[i64]) -> Result<(bool, i64), ScreenShareError> {
        if result.len() < 2 {
            error!("Unexpected Lua script result length: {}", result.len());
            return Err(ScreenShareError::InternalError);
        }
        Ok((result[0] == 1, result[1]))
    }

    /// Check if a screen share slot is available (does not reserve it).
    pub async fn check(
        &self,
        counter: &ShareCounter,
        max_shares: u32,
    ) -> Result<(), ScreenShareError> {
        let (allowed, _) = self.run_script(counter, max_shares, "check").await?;
        if allowed {
            Ok(())
        } else {
            Err(ScreenShareError::LimitReached)
        }
    }

    /// Atomically reserve a screen share slot. Returns error if limit reached.
    pub async fn start(
        &self,
        counter: &ShareCounter,
        max_shares: u32,
    ) -> Result<(), ScreenShareError> {
        let (allowed, _) = self.run_script(counter, max_shares, "start").await?;
        if allowed {
            Ok(())
        } else {
            Err(ScreenShareError::LimitReached)
        }
    }

    /// Reserve a slot for a room whose own count of the slots it holds is
    /// `held` (see [`crate::voice::sfu::Room::held_share_slots`]).
    ///
    /// The room's own count decides first: when the room already holds
    /// `max_shares` slots, the start is refused without asking the store
    /// and the count is left as it was (this also holds the limit after the
    /// store's counter expired). Otherwise the slot counts as held before
    /// the store is asked. When the store refuses for the limit, its counter
    /// is compared with the slots the room holds: a release that never
    /// reached the store (a store error at a stop) left it higher, so it is
    /// lowered to the room's count and the start is tried once more. A
    /// store error refuses the start with that error. So the store's counter
    /// refuses a start the room's count allows only on a store error, or
    /// when starts that arrive together meet a counter a store problem left
    /// high (a release that did not reach it, or a start whose answer was
    /// lost); one or more of them are then refused, and starting again
    /// works.
    pub async fn reserve(
        &self,
        counter: &ShareCounter,
        held: &AtomicI64,
        max_shares: u32,
    ) -> Result<(), ScreenShareError> {
        // The room's own count decides first: a room that already holds as
        // many slots as its limit allows is refused without asking the store.
        if held.fetch_add(1, Ordering::AcqRel) >= i64::from(max_shares) {
            held.fetch_sub(1, Ordering::AcqRel);
            return Err(ScreenShareError::LimitReached);
        }
        let result = match self.start(counter, max_shares).await {
            Err(ScreenShareError::LimitReached) => {
                // This start is not in the store; every other slot the room
                // counts may be (starts and stops in flight included).
                let others = held.load(Ordering::Acquire) - 1;
                match self
                    .run_script_with_extra(counter, 0, "lower", &[others.max(0).to_string()])
                    .await
                {
                    Ok((_, before_retry)) if before_retry < i64::from(max_shares) => {
                        warn!(
                            counter = %counter,
                            count = before_retry,
                            "Screen share counter compared with the room's shares; trying the start again"
                        );
                        self.start(counter, max_shares).await
                    }
                    Ok(_) => Err(ScreenShareError::LimitReached),
                    Err(e) => {
                        warn!(counter = %counter, error = ?e, "Could not compare the screen share counter");
                        Err(e)
                    }
                }
            }
            other => other,
        };
        if result.is_err() {
            held.fetch_sub(1, Ordering::AcqRel);
        }
        result
    }

    /// Release `count` slots of a room whose own count is `held`. The slots
    /// stop counting as held when the store has answered the release (or the
    /// call failed), whatever it answered.
    pub async fn release(&self, counter: &ShareCounter, held: &AtomicI64, count: usize) {
        if count == 0 {
            return;
        }
        if count == 1 {
            self.stop(counter).await;
        } else {
            self.stop_n(counter, count).await;
        }
        held.fetch_sub(i64::try_from(count).unwrap_or(i64::MAX), Ordering::AcqRel);
    }

    /// Release a screen share slot (decrements if count > 0).
    pub async fn stop(&self, counter: &ShareCounter) {
        // max_shares arg is unused by "stop" op, pass 0
        if let Err(e) = self.run_script(counter, 0, "stop").await {
            warn!(
                counter = %counter,
                error = ?e,
                "Failed to decrement screen share counter"
            );
        }
    }

    /// Release N screen share slots at once (atomic batch decrement).
    ///
    /// Used when a user with multiple active screen shares leaves.
    /// Clamps to zero if `count` exceeds the current counter value.
    pub async fn stop_n(&self, counter: &ShareCounter, count: usize) {
        if count == 0 {
            return;
        }
        // max_shares arg is unused by "stop_n" op, pass 0
        if let Err(e) = self
            .run_script_with_extra(counter, 0, "stop_n", &[count.to_string()])
            .await
        {
            warn!(
                counter = %counter,
                count = count,
                error = ?e,
                "Failed to batch-decrement screen share counter"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // =========================================================================
    // ScreenShareInfo Tests
    // =========================================================================

    #[test]
    fn test_screen_share_info_creation() {
        let before = chrono::Utc::now();
        let stream_id = Uuid::new_v4();
        let user_id = Uuid::new_v4();
        let info = ScreenShareInfo::new(
            stream_id,
            user_id,
            "alice".to_string(),
            "Display 1".to_string(),
            true,
            Quality::High,
        );
        let after = chrono::Utc::now();

        assert_eq!(info.stream_id, stream_id);
        assert_eq!(info.user_id, user_id);
        assert_eq!(info.username, "alice");
        assert_eq!(info.source_label, "Display 1");
        assert!(info.has_audio);
        assert_eq!(info.quality, Quality::High);
        assert!(info.started_at >= before && info.started_at <= after);
    }

    #[test]
    fn test_screen_share_info_without_audio() {
        let before = chrono::Utc::now();
        let user_id = Uuid::new_v4();
        let info = ScreenShareInfo::new(
            Uuid::new_v4(),
            user_id,
            "bob".to_string(),
            "Firefox".to_string(),
            false,
            Quality::Medium,
        );
        let after = chrono::Utc::now();

        assert!(!info.has_audio);
        assert_eq!(info.quality, Quality::Medium);
        assert!(info.started_at >= before && info.started_at <= after);
    }

    #[test]
    fn test_screen_share_info_serialization() {
        let stream_id = Uuid::new_v4();
        let user_id = Uuid::new_v4();
        let info = ScreenShareInfo::new(
            stream_id,
            user_id,
            "alice".to_string(),
            "Display 1".to_string(),
            true,
            Quality::High,
        );

        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("\"stream_id\""));
        assert!(json.contains("\"username\":\"alice\""));
        assert!(json.contains("\"source_label\":\"Display 1\""));
        assert!(json.contains("\"has_audio\":true"));
        assert!(json.contains("\"started_at\""));

        // Roundtrip
        let deserialized: ScreenShareInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.stream_id, stream_id);
        assert_eq!(deserialized.user_id, user_id);
        assert_eq!(deserialized.username, "alice");
    }

    // =========================================================================
    // validate_source_label Tests
    // =========================================================================

    #[test]
    fn test_validate_source_label_valid_simple() {
        assert!(validate_source_label("Display 1").is_ok());
        assert!(validate_source_label("Firefox").is_ok());
        assert!(validate_source_label("Google Chrome").is_ok());
    }

    #[test]
    fn test_validate_source_label_valid_with_punctuation() {
        assert!(validate_source_label("Display #1").is_ok());
        assert!(validate_source_label("My App (Window)").is_ok());
        assert!(validate_source_label("VS Code - project.rs").is_ok());
        assert!(validate_source_label("Terminal: bash").is_ok());
        assert!(validate_source_label("What's this?").is_ok());
        assert!(validate_source_label("File \"test.txt\"").is_ok());
    }

    #[test]
    fn test_validate_source_label_valid_unicode_alphanumeric() {
        // Unicode letters and numbers should be valid
        assert!(validate_source_label("日本語アプリ").is_ok());
        assert!(validate_source_label("Écran 2").is_ok());
        assert!(validate_source_label("Fenêtre principale").is_ok());
    }

    #[test]
    fn test_validate_source_label_empty() {
        // Empty string should be valid (no invalid chars)
        assert!(validate_source_label("").is_ok());
    }

    #[test]
    fn test_validate_source_label_too_long() {
        let long_label = "a".repeat(256);
        assert_eq!(
            validate_source_label(&long_label),
            Err(ScreenShareError::InvalidSourceLabel)
        );

        // Exactly 255 should be ok
        let max_label = "a".repeat(255);
        assert!(validate_source_label(&max_label).is_ok());
    }

    #[test]
    fn test_validate_source_label_invalid_chars() {
        // Control characters (null) should be invalid
        assert_eq!(
            validate_source_label("test\x00null"),
            Err(ScreenShareError::InvalidSourceLabel)
        );

        // Note: tab (\t) is whitespace in Rust and thus allowed by is_whitespace()
        // This is intentional - tabs are valid whitespace in source labels
        assert!(validate_source_label("test\ttab").is_ok());

        // Unusual symbols not in allowed list
        assert_eq!(
            validate_source_label("test<script>"),
            Err(ScreenShareError::InvalidSourceLabel)
        );
        assert_eq!(
            validate_source_label("test|pipe"),
            Err(ScreenShareError::InvalidSourceLabel)
        );
        assert_eq!(
            validate_source_label("test\\backslash"),
            Err(ScreenShareError::InvalidSourceLabel)
        );
    }

    // =========================================================================
    // ScreenShareError Tests
    // =========================================================================

    #[test]
    fn test_screen_share_error_serialization() {
        // All variants should serialize to SCREAMING_SNAKE_CASE
        let test_cases = [
            (ScreenShareError::NoPermission, "NO_PERMISSION"),
            (ScreenShareError::LimitReached, "LIMIT_REACHED"),
            (ScreenShareError::NotInChannel, "NOT_IN_CHANNEL"),
            (ScreenShareError::QualityNotAllowed, "QUALITY_NOT_ALLOWED"),
            (
                ScreenShareError::RenegotiationFailed,
                "RENEGOTIATION_FAILED",
            ),
            (ScreenShareError::InternalError, "INTERNAL_ERROR"),
            (ScreenShareError::InvalidSourceLabel, "INVALID_SOURCE_LABEL"),
            (ScreenShareError::AlreadySharing, "ALREADY_SHARING"),
        ];

        for (error, expected) in test_cases {
            let json = serde_json::to_string(&error).unwrap();
            assert_eq!(json, format!("\"{expected}\""));
        }
    }

    #[test]
    fn test_screen_share_error_deserialization() {
        let error: ScreenShareError = serde_json::from_str("\"NO_PERMISSION\"").unwrap();
        assert_eq!(error, ScreenShareError::NoPermission);

        let error: ScreenShareError = serde_json::from_str("\"LIMIT_REACHED\"").unwrap();
        assert_eq!(error, ScreenShareError::LimitReached);
    }

    #[test]
    fn test_screen_share_error_equality() {
        assert_eq!(
            ScreenShareError::NoPermission,
            ScreenShareError::NoPermission
        );
        assert_ne!(
            ScreenShareError::NoPermission,
            ScreenShareError::LimitReached
        );
    }
}
