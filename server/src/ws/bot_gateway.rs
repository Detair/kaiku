//! Bot Gateway WebSocket
//!
//! Dedicated WebSocket endpoint for bot applications with separate event handling
//! and rate limiting from the user gateway.

use axum::extract::ws::{Message, WebSocket};
use axum::extract::{State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use fred::interfaces::{ClientLike, EventInterface, KeysInterface, PubsubInterface};
use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tracing::{error, info, instrument, warn};
use uuid::Uuid;

use crate::api::AppState;
use crate::auth::kdf::{self, KdfError};
use crate::auth::AuthError;
use crate::ratelimit::RateLimitCategory;

/// Events that bots can send to the server.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BotClientEvent {
    /// Send a message to a channel.
    MessageCreate {
        /// Channel ID to send to.
        channel_id: Uuid,
        /// Message content.
        content: String,
    },
    /// Respond to a slash command invocation.
    CommandResponse {
        /// Interaction ID (from `CommandInvoked` event).
        interaction_id: Uuid,
        /// Response content.
        content: String,
        /// Whether the response is ephemeral (only visible to invoker).
        ephemeral: bool,
    },
}

/// Events that the server sends to bots.
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum BotServerEvent {
    /// A slash command was invoked.
    CommandInvoked {
        /// Unique interaction ID for this invocation.
        interaction_id: Uuid,
        /// Command name.
        command_name: String,
        /// Guild where command was invoked (null for DM commands).
        guild_id: Option<Uuid>,
        /// Channel where command was invoked.
        channel_id: Uuid,
        /// User who invoked the command.
        user_id: Uuid,
        /// Command options/arguments.
        options: serde_json::Value,
    },
    /// A user interacted with a message component (button / select) owned by this bot.
    ComponentInvoked {
        /// Unique interaction ID for this click.
        interaction_id: Uuid,
        /// The component's bot-defined routing key.
        custom_id: String,
        /// Message carrying the component.
        message_id: Uuid,
        /// Guild where the interaction happened (null for DMs).
        guild_id: Option<Uuid>,
        /// Channel where the interaction happened.
        channel_id: Uuid,
        /// User who clicked.
        user_id: Uuid,
        /// Selected values (select menus); empty for buttons.
        values: Vec<String>,
    },
    /// A message was created in a channel the bot has access to.
    MessageCreated {
        /// Message ID.
        message_id: Uuid,
        /// Channel ID.
        channel_id: Uuid,
        /// Guild ID (null for DMs).
        guild_id: Option<Uuid>,
        /// Author user ID.
        user_id: Uuid,
        /// Message content.
        content: String,
    },
    /// Bot was added to a guild.
    GuildJoined {
        /// Guild ID.
        guild_id: Uuid,
        /// Guild name.
        guild_name: String,
    },
    /// Bot was removed from a guild.
    GuildLeft {
        /// Guild ID.
        guild_id: Uuid,
    },
    /// A member joined a guild the bot is installed in.
    MemberJoined {
        /// Guild ID.
        guild_id: Uuid,
        /// User ID of the new member.
        user_id: Uuid,
        /// Username of the new member.
        username: String,
        /// Display name of the new member.
        display_name: String,
    },
    /// A member left a guild the bot is installed in.
    MemberLeft {
        /// Guild ID.
        guild_id: Uuid,
        /// User ID of the departing member.
        user_id: Uuid,
    },
    /// Error occurred.
    Error {
        /// Error code.
        code: String,
        /// Error message.
        message: String,
    },
}

/// Why a bot was not signed in.
enum BotAuthError {
    /// Refused, or failed, with this answer.
    Answer(StatusCode, String),
    /// Too many checks run at once; the token was not checked.
    Busy,
}

/// Authenticate bot token and return bot user ID and application ID.
///
/// Token format: `bot_user_id.secret` to enable indexed lookup
#[instrument(skip(pool, token))]
async fn authenticate_bot_token(pool: &PgPool, token: &str) -> Result<(Uuid, Uuid), BotAuthError> {
    let refused = |why: &str| BotAuthError::Answer(StatusCode::UNAUTHORIZED, why.to_string());
    let failed = || {
        BotAuthError::Answer(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error".to_string(),
        )
    };

    // Parse token format: "bot_user_id.secret"
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() != 2 {
        return Err(refused("Invalid token format"));
    }

    let bot_user_id = Uuid::parse_str(parts[0]).map_err(|_| refused("Invalid token format"))?;

    // Look up the specific bot application (indexed query)
    let app = sqlx::query!(
        r#"
        SELECT id, token_hash
        FROM bot_applications
        WHERE bot_user_id = $1 AND token_hash IS NOT NULL
        "#,
        bot_user_id
    )
    .fetch_optional(pool)
    .await
    .map_err(|e| {
        error!("Database error during bot auth: {}", e);
        failed()
    })?
    .ok_or_else(|| refused("Invalid bot token"))?;

    // Verify the token hash (constant-time operation)
    let token_hash_str = app.token_hash.ok_or_else(|| refused("Invalid bot token"))?;

    match kdf::verify(kdf::Lane::Interactive, token, &token_hash_str).await {
        Ok(true) => {}
        Ok(false) => return Err(refused("Invalid bot token")),
        Err(KdfError::Busy) => return Err(BotAuthError::Busy),
        Err(e) => {
            error!("Failed to check the bot token: {}", e);
            return Err(failed());
        }
    }

    Ok((bot_user_id, app.id))
}

/// Extract bot token from WebSocket upgrade request.
fn extract_bot_token(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bot "))
        .map(|s| s.to_string())
}

/// Query parameters for the bot gateway.
#[derive(Debug, Deserialize)]
pub struct BotGatewayQuery {
    /// Comma-separated list of intents (e.g., `messages,members,commands`).
    #[serde(default)]
    pub intents: Option<String>,
}

/// Bot gateway WebSocket handler.
///
/// The route is IP rate limited and IP-blocked after repeated failures, like
/// the password login; every wrong token counts as a failed sign-in.
#[instrument(skip(state, ws, headers, query, ip))]
pub async fn bot_gateway_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    headers: HeaderMap,
    ip: Option<axum::Extension<crate::ratelimit::NormalizedIp>>,
    axum::extract::Query(query): axum::extract::Query<BotGatewayQuery>,
) -> Result<Response, (StatusCode, String)> {
    // The bot gateway's own failed-sign-in block (not the login's).
    if let (Some(rl), Some(ip)) = (&state.rate_limiter, &ip) {
        let blocked = match rl.is_bot_gateway_blocked(&ip.0 .0).await {
            Ok(blocked) => blocked,
            Err(_) => !rl.allow_during_outage(RateLimitCategory::FailedAuth),
        };
        if blocked {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                "Too many failed sign-ins from this address; try again later".to_string(),
            ));
        }
    }

    // Extract token from headers
    let token = extract_bot_token(&headers).ok_or_else(|| {
        (
            StatusCode::UNAUTHORIZED,
            "Missing or invalid Authorization header (expected: `Bot <token>`)".to_string(),
        )
    })?;

    // Authenticate bot; a wrong token feeds the failed-auth IP block.
    let (bot_user_id, application_id) = match authenticate_bot_token(&state.db, &token).await {
        Ok(ids) => ids,
        // Not checked, so not a failed sign-in.
        Err(BotAuthError::Busy) => return Ok(AuthError::Busy.into_response()),
        Err(BotAuthError::Answer(status, message)) => {
            if status == StatusCode::UNAUTHORIZED {
                if let (Some(rl), Some(ip)) = (&state.rate_limiter, &ip) {
                    if rl.record_bot_gateway_failure(&ip.0 .0).await.is_err()
                        && !rl.allow_during_outage(RateLimitCategory::FailedAuth)
                    {
                        return Err((
                            StatusCode::SERVICE_UNAVAILABLE,
                            "Service temporarily unavailable".to_string(),
                        ));
                    }
                }
            }
            return Err((status, message));
        }
    };

    // Parse intents from query parameter
    let intents: Vec<String> = if let Some(intents_str) = query.intents {
        intents_str
            .split(',')
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    } else {
        // Default: commands only (backward compatible)
        vec!["commands".to_string()]
    };

    info!(
        bot_user_id = %bot_user_id,
        application_id = %application_id,
        ?intents,
        "Bot authenticated for gateway"
    );

    // Upgrade to WebSocket
    Ok(ws.on_upgrade(move |socket| handle_bot_socket(socket, state, bot_user_id, intents)))
}

/// Check if an event should be forwarded based on declared intents.
fn intent_permits_event(intents: &[String], event: &BotServerEvent) -> bool {
    match event {
        // Commands are always forwarded (default intent)
        BotServerEvent::CommandInvoked { .. } => true,
        // Component interactions require the "components" intent
        BotServerEvent::ComponentInvoked { .. } => intents.iter().any(|i| i == "components"),
        // Messages require "messages" intent
        BotServerEvent::MessageCreated { .. } => intents.iter().any(|i| i == "messages"),
        // Member events require "members" intent
        BotServerEvent::MemberJoined { .. } | BotServerEvent::MemberLeft { .. } => {
            intents.iter().any(|i| i == "members")
        }
        // Lifecycle and error events are always forwarded
        BotServerEvent::GuildJoined { .. }
        | BotServerEvent::GuildLeft { .. }
        | BotServerEvent::Error { .. } => true,
    }
}

/// Handle bot WebSocket connection.
async fn handle_bot_socket(
    socket: WebSocket,
    state: AppState,
    bot_user_id: Uuid,
    intents: Vec<String>,
) {
    let (mut sender, mut receiver) = socket.split();

    // Counted as an open socket and told about a server shutdown like a
    // user socket: Close 1012, then the clean-up below.
    let _open = state.ws_connections.track_bot(bot_user_id);
    let shutdown = state.ws_connections.shutdown_token();

    // Create Redis subscriber for bot events
    let redis_client = state.redis.clone();
    let bot_channel = format!("bot:{bot_user_id}");

    // Spawn subscriber task
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<BotServerEvent>();
    let subscriber_intents = intents.clone();
    let subscriber_db = state.db.clone();
    let subscriber_handle = tokio::spawn(async move {
        let subscriber = redis_client.clone_new();
        let _connect_handle = subscriber.connect();

        if let Err(e) = subscriber.wait_for_connect().await {
            error!("Bot subscriber connection failed: {}", e);
            return;
        }

        let mut pubsub_stream = subscriber.message_rx();

        // Subscribe to bot's Redis channel
        if let Err(e) = subscriber.subscribe(&bot_channel).await {
            error!("Failed to subscribe to bot channel: {}", e);
            return;
        }

        info!("Bot subscribed to Redis channel: {}", bot_channel);

        // Listen for messages
        while let Ok(message) = pubsub_stream.recv().await {
            if let Some(raw) = message.value.as_bytes() {
                match String::from_utf8(raw.to_vec()) {
                    Ok(payload) => match serde_json::from_str::<BotServerEvent>(&payload) {
                        Ok(event) => {
                            // Filter events based on declared intents
                            if !intent_permits_event(&subscriber_intents, &event) {
                                continue;
                            }
                            if !bot_may_receive(&subscriber_db, bot_user_id, &event).await {
                                continue;
                            }
                            if tx.send(event).is_err() {
                                break; // Receiver dropped, connection closed
                            }
                        }
                        Err(e) => {
                            warn!("Failed to deserialize bot event: {}", e);
                        }
                    },
                    Err(e) => {
                        warn!("Failed to decode bot event payload as UTF-8: {}", e);
                    }
                }
            }
        }
    });

    // Handle incoming messages from bot
    let state_clone = state.clone();
    let (error_tx, mut error_rx) = tokio::sync::mpsc::unbounded_channel::<BotServerEvent>();
    let mut bot_receiver = tokio::spawn(async move {
        while let Some(Ok(msg)) = receiver.next().await {
            if let Message::Text(text) = msg {
                match serde_json::from_str::<BotClientEvent>(&text) {
                    Ok(event) => {
                        if let Err(e) = handle_bot_event(event, &state_clone, bot_user_id).await {
                            error!("Error handling bot event: {}", e);
                            let _ = error_tx.send(BotServerEvent::Error {
                                code: "HANDLER_ERROR".to_string(),
                                message: e,
                            });
                        }
                    }
                    Err(e) => {
                        warn!("Failed to parse bot message: {}", e);
                        let _ = error_tx.send(BotServerEvent::Error {
                            code: "INVALID_JSON".to_string(),
                            message: format!("Failed to parse message: {e}"),
                        });
                    }
                }
            }
        }
    });

    // Forward events to bot (both Redis events and error events), until the
    // connection ends or the server shuts down. A send to a bot that does not
    // read is interrupted by the shutdown too.
    let mut shutting_down = false;
    loop {
        let event = tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                shutting_down = true;
                break;
            }
            Some(evt) = rx.recv() => evt,
            Some(err_evt) = error_rx.recv() => err_evt,
            // The bot closed the connection, or its reader panicked: without
            // a reader the bot's commands would be ignored silently.
            _ = &mut bot_receiver => break,
            else => break,
        };

        match serde_json::to_string(&event) {
            Ok(json) => {
                let sent = shutdown
                    .run_until_cancelled(sender.send(Message::Text(json.into())))
                    .await;
                match sent {
                    Some(Ok(())) => {}
                    Some(Err(_)) => break, // Connection closed
                    None => {
                        shutting_down = true;
                        break;
                    }
                }
            }
            Err(e) => {
                error!("Failed to serialize bot event: {}", e);
            }
        }
    }
    if shutting_down {
        info!(bot_user_id = %bot_user_id, "Server shutting down: closing bot gateway socket");
        let close = sender.send(Message::Close(Some(axum::extract::ws::CloseFrame {
            code: super::handlers::CLOSE_SERVICE_RESTART,
            reason: super::handlers::CLOSE_REASON_RESTART.into(),
        })));
        let _ = tokio::time::timeout(super::handlers::CLOSE_FLUSH_TIMEOUT, close).await;
    }

    // Cleanup
    bot_receiver.abort();
    subscriber_handle.abort();
    info!(bot_user_id = %bot_user_id, "Bot disconnected from gateway");
}

/// Interactions (slash commands, component clicks) reach the bot only while
/// it is installed in the guild and can view the channel. The invoking side
/// checks this too; this is the last gate before the socket, so a component
/// click or an interaction queued before an uninstall cannot slip through.
/// Fails closed on a database error.
async fn bot_may_receive(pool: &sqlx::PgPool, bot_user_id: Uuid, event: &BotServerEvent) -> bool {
    let channel_id = match event {
        BotServerEvent::CommandInvoked { channel_id, .. }
        | BotServerEvent::ComponentInvoked { channel_id, .. } => *channel_id,
        _ => return true,
    };
    match crate::permissions::bot_can_use_channel(
        pool,
        bot_user_id,
        channel_id,
        crate::permissions::GuildPermissions::empty(),
    )
    .await
    {
        Ok(allowed) => {
            if !allowed {
                warn!(
                    bot_user_id = %bot_user_id,
                    channel_id = %channel_id,
                    "Interaction dropped: bot cannot view the channel"
                );
            }
            allowed
        }
        Err(e) => {
            warn!(error = %e, "Interaction dropped: bot permission check failed");
            false
        }
    }
}

/// Refuse bot writes into a channel whose optional feature is off (forum
/// channels while the forum feature is off).
async fn ensure_channel_writable(state: &AppState, channel_id: Uuid) -> Result<(), String> {
    let channel = crate::db::find_channel_by_id(&state.db, channel_id)
        .await
        .map_err(|e| {
            error!("Failed to look up channel: {e}");
            "Failed to verify channel".to_string()
        })?
        .ok_or_else(|| "Channel not found".to_string())?;
    if crate::features::channel_writable(&state.config.optional_features, &channel.channel_type) {
        Ok(())
    } else {
        Err(crate::features::FEATURE_DISABLED_MESSAGE.to_string())
    }
}

/// Handle events from bot.
#[instrument(skip(state))]
async fn handle_bot_event(
    event: BotClientEvent,
    state: &AppState,
    bot_user_id: Uuid,
) -> Result<(), String> {
    if let Some(rate_limiter) = &state.rate_limiter {
        let identifier = format!("bot_ws:{bot_user_id}");
        let rate_result = match rate_limiter
            .check(RateLimitCategory::WsMessage, &identifier)
            .await
        {
            Ok(result) => Some(result),
            // WebSocket limits fail open while Valkey is unavailable.
            Err(_) if rate_limiter.allow_during_outage(RateLimitCategory::WsMessage) => None,
            Err(e) => {
                warn!(error = %e, bot_user_id = %bot_user_id, "Bot WS rate limit check failed");
                return Err("Bot rate limiting unavailable".to_string());
            }
        };

        if let Some(rate_result) = rate_result.filter(|r| !r.allowed) {
            return Err(format!(
                "Rate limit exceeded; retry after {} seconds",
                rate_result.retry_after
            ));
        }
    }

    match event {
        BotClientEvent::MessageCreate {
            channel_id,
            content,
        } => {
            // Validate content length
            if let Err(e) = crate::chat::types::validate_message_content(&content) {
                return Err(e
                    .message
                    .as_ref()
                    .map(|m| m.to_string())
                    .unwrap_or_else(|| "Invalid message content".to_string()));
            }

            info!(
                bot_user_id = %bot_user_id,
                channel_id = %channel_id,
                "Bot sending message"
            );

            // The bot needs VIEW_CHANNEL and SEND_MESSAGES in the channel,
            // from its installation's @everyone, its roles and the channel
            // overrides (the same rights decide which messages it receives).
            let perms =
                crate::permissions::bot_channel_permissions(&state.db, bot_user_id, channel_id)
                    .await
                    .map_err(|e| {
                        error!("Failed to check bot channel permissions: {e}");
                        "Failed to verify channel access".to_string()
                    })?;
            let allowed = perms.is_some_and(|p| {
                p.has(crate::permissions::GuildPermissions::VIEW_CHANNEL)
                    && p.has(crate::permissions::GuildPermissions::SEND_MESSAGES)
            });
            if !allowed {
                warn!(
                    bot_user_id = %bot_user_id,
                    channel_id = %channel_id,
                    "Bot attempted to send message to unauthorized channel"
                );
                return Err("Bot cannot send messages in this channel".to_string());
            }

            ensure_channel_writable(state, channel_id).await?;

            // Create message as bot user
            let message = crate::db::create_message(
                &state.db,
                channel_id,
                bot_user_id,
                &content,
                false, // Not encrypted (bots send plain text)
                None,  // No nonce
                None,  // No reply_to
            )
            .await
            .map_err(|e| {
                error!("Failed to create bot message: {e}");
                format!("Failed to create message: {e}")
            })?;

            // Broadcast message to channel subscribers
            crate::ws::broadcast_to_channel(
                &state.redis,
                channel_id,
                &crate::ws::ServerEvent::MessageNew {
                    channel_id,
                    message: serde_json::json!({
                        "id": message.id,
                        "channel_id": channel_id,
                        "author": {
                            "id": bot_user_id,
                        },
                        "content": message.content,
                        "encrypted": message.encrypted,
                        "nonce": message.nonce,
                        "reply_to": message.reply_to,
                        "created_at": message.created_at.to_rfc3339(),
                    }),
                },
            )
            .await
            .map_err(|e| {
                warn!("Failed to broadcast bot message: {e}");
                format!("Failed to broadcast: {e}")
            })?;
        }
        BotClientEvent::CommandResponse {
            interaction_id,
            content,
            ephemeral,
        } => {
            // Validate content length
            if let Err(e) = crate::chat::types::validate_message_content(&content) {
                return Err(e
                    .message
                    .as_ref()
                    .map(|m| m.to_string())
                    .unwrap_or_else(|| "Invalid response content".to_string()));
            }

            info!(
                interaction_id = %interaction_id,
                ephemeral = ephemeral,
                "Bot responding to command"
            );

            let owner_key = format!("interaction:{interaction_id}:owner");
            let expected_owner = state
                .redis
                .get::<Option<String>, _>(&owner_key)
                .await
                .map_err(|e| {
                    error!(
                        interaction_id = %interaction_id,
                        error = %e,
                        "Failed to fetch interaction owner"
                    );
                    "Failed to validate interaction ownership".to_string()
                })?
                .ok_or_else(|| "Interaction not found or expired".to_string())?;

            let bot_user_id_str = bot_user_id.to_string();
            if expected_owner != bot_user_id_str {
                warn!(
                    interaction_id = %interaction_id,
                    bot_user_id = %bot_user_id,
                    expected_owner = %expected_owner,
                    "Bot attempted to respond to interaction it does not own"
                );
                return Err("Interaction does not belong to this bot".to_string());
            }

            // Where the response goes (the invoking user and channel).
            let context_key = format!("interaction:{interaction_id}:context");
            let context_raw: Option<String> = state.redis.get(&context_key).await.map_err(|e| {
                error!("Failed to fetch interaction context: {e}");
                format!("Failed to fetch interaction context: {e}")
            })?;

            let Some(context_raw) = context_raw else {
                warn!(interaction_id = %interaction_id, "Interaction context not found");
                return Err("Interaction not found or expired".to_string());
            };

            let context: serde_json::Value = serde_json::from_str(&context_raw).map_err(|e| {
                error!("Failed to parse interaction context: {e}");
                format!("Failed to parse interaction context: {e}")
            })?;

            let user_id = context["user_id"]
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .ok_or("Invalid user_id in interaction context")?;
            let channel_id = context["channel_id"]
                .as_str()
                .and_then(|s| Uuid::parse_str(s).ok())
                .ok_or("Invalid channel_id in interaction context")?;
            let command_name = context["command_name"]
                .as_str()
                .ok_or("Invalid command_name in interaction context")?
                .to_string();

            // The bot must still be installed and see the channel; a
            // message into the channel also needs SEND_MESSAGES. Checked
            // now, not at invocation: the bot may have been removed or
            // lost a role since.
            let required = if ephemeral {
                crate::permissions::GuildPermissions::empty()
            } else {
                crate::permissions::GuildPermissions::SEND_MESSAGES
            };
            let allowed = crate::permissions::bot_can_use_channel(
                &state.db,
                bot_user_id,
                channel_id,
                required,
            )
            .await
            .map_err(|e| {
                error!("Failed to check bot channel permissions: {e}");
                "Failed to verify channel access".to_string()
            })?;
            if !allowed {
                warn!(
                    interaction_id = %interaction_id,
                    bot_user_id = %bot_user_id,
                    channel_id = %channel_id,
                    "Bot response refused: not installed or no channel rights"
                );
                return Err("Bot cannot send messages in this channel".to_string());
            }

            // Store command response in Redis with expiry (5 minutes)
            // The command invoker's WebSocket client will poll/listen for this
            let response_key = format!("interaction:{interaction_id}:response");
            let response_data = serde_json::json!({
                "content": content,
                "ephemeral": ephemeral,
                "bot_user_id": bot_user_id,
            });

            let was_set: bool = state
                .redis
                .set(
                    &response_key,
                    response_data.to_string(),
                    Some(fred::types::Expiration::EX(300)),
                    Some(fred::types::SetOptions::NX),
                    false,
                )
                .await
                .map_err(|e| {
                    error!("Failed to store command response: {e}");
                    format!("Failed to store response: {e}")
                })?;

            if !was_set {
                return Err("Response already provided for this interaction".to_string());
            }

            // Publish event to notify waiting clients
            state
                .redis
                .publish::<(), _, _>(
                    format!("interaction:{interaction_id}"),
                    response_data.to_string(),
                )
                .await
                .map_err(|e| {
                    error!("Failed to publish command response: {e}");
                    format!("Failed to publish response: {e}")
                })?;

            let bot_user = crate::db::find_user_by_id(&state.db, bot_user_id)
                .await
                .map_err(|e| format!("Failed to look up bot user: {e}"))?;
            let bot_name = bot_user
                .as_ref()
                .map(|u| u.display_name.clone())
                .unwrap_or_else(|| "Bot".to_string());

            if ephemeral {
                // Ephemeral: only deliver to the invoking user
                crate::ws::broadcast_to_user(
                    &state.redis,
                    user_id,
                    &crate::ws::ServerEvent::CommandResponse {
                        interaction_id,
                        content,
                        command_name,
                        bot_name,
                        channel_id,
                        ephemeral: true,
                    },
                )
                .await
                .map_err(|e| {
                    warn!("Failed to deliver ephemeral command response: {e}");
                    format!("Failed to deliver response: {e}")
                })?;
            } else {
                // Non-ephemeral: insert a real message and broadcast to channel
                ensure_channel_writable(state, channel_id).await?;
                let message = crate::db::create_message(
                    &state.db,
                    channel_id,
                    bot_user_id,
                    &content,
                    false,
                    None,
                    None,
                )
                .await
                .map_err(|e| {
                    error!("Failed to create bot command response message: {e}");
                    format!("Failed to create message: {e}")
                })?;

                let author_json = if let Some(ref u) = bot_user {
                    serde_json::json!({
                        "id": u.id,
                        "username": u.username,
                        "display_name": u.display_name,
                        "avatar_url": u.avatar_url,
                        "status": crate::chat::types::AUTHOR_STATUS_PLACEHOLDER,
                    })
                } else {
                    serde_json::json!({
                        "id": bot_user_id,
                        "username": "bot",
                        "display_name": "Bot",
                        "avatar_url": null,
                        "status": "offline",
                    })
                };

                crate::ws::broadcast_to_channel(
                    &state.redis,
                    channel_id,
                    &crate::ws::ServerEvent::MessageNew {
                        channel_id,
                        message: serde_json::json!({
                            "id": message.id,
                            "channel_id": channel_id,
                            "author": author_json,
                            "content": message.content,
                            "encrypted": message.encrypted,
                            "nonce": message.nonce,
                            "reply_to": message.reply_to,
                            "created_at": message.created_at.to_rfc3339(),
                        }),
                    },
                )
                .await
                .map_err(|e| {
                    warn!("Failed to broadcast bot command response: {e}");
                    format!("Failed to broadcast: {e}")
                })?;
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod feature_gate_tests {
    use fred::interfaces::KeysInterface;
    use sqlx::PgPool;
    use uuid::Uuid;

    use super::{handle_bot_event, BotClientEvent};
    use crate::api::{AppState, AppStateConfig};
    use crate::config::Config;
    use crate::features::{OptionalFeatures, FEATURE_DISABLED_MESSAGE};

    async fn state_with(pool: PgPool, forum: bool) -> AppState {
        let mut config = Config::default_for_test();
        config.optional_features = OptionalFeatures {
            forum,
            ..OptionalFeatures::default()
        };
        let redis = crate::db::create_redis_client(&config.redis_url)
            .await
            .expect("connect test Redis");
        let sfu = crate::voice::SfuServer::new(std::sync::Arc::new(config.clone()), None)
            .expect("SfuServer");
        AppState::new(AppStateConfig {
            db: pool,
            redis,
            config,
            s3: None,
            sfu,
            rate_limiter: None,
            screen_share_limiter: None,
            email: None,
            oidc_manager: None,
            http_client: reqwest::Client::new(),
        })
    }

    /// A bot installed in a fresh guild whose @everyone may write in its forum channel.
    async fn bot_in_forum(pool: &PgPool) -> (Uuid, Uuid) {
        let name = format!("bot_{}", &Uuid::new_v4().simple().to_string()[..8]);
        let bot = crate::db::create_user(pool, &name, "Bot", None, "hash")
            .await
            .expect("bot user");
        let guild = Uuid::now_v7();
        sqlx::query("INSERT INTO guilds (id, name, owner_id) VALUES ($1, 'g', $2)")
            .bind(guild)
            .bind(bot.id)
            .execute(pool)
            .await
            .unwrap();
        let forum = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO channels (id, guild_id, name, channel_type) VALUES ($1, $2, 'board', 'forum')",
        )
        .bind(forum)
        .bind(guild)
        .execute(pool)
        .await
        .unwrap();
        // Installed bot application; @everyone may view and write.
        let owner = crate::db::create_user(pool, &format!("{name}_o"), "Owner", None, "hash")
            .await
            .expect("owner");
        sqlx::query("UPDATE guilds SET owner_id = $1 WHERE id = $2")
            .bind(owner.id)
            .bind(guild)
            .execute(pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO guild_roles (id, guild_id, name, permissions, position, is_default)
             VALUES ($1, $2, '@everyone', $3, 0, true)",
        )
        .bind(Uuid::now_v7())
        .bind(guild)
        .bind(
            (crate::permissions::GuildPermissions::VIEW_CHANNEL
                | crate::permissions::GuildPermissions::SEND_MESSAGES)
                .to_db(),
        )
        .execute(pool)
        .await
        .unwrap();
        let app = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO bot_applications (id, owner_id, name, bot_user_id) VALUES ($1, $2, $3, $4)",
        )
        .bind(app)
        .bind(owner.id)
        .bind(&name)
        .bind(bot.id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO guild_bot_installations (guild_id, application_id, installed_by) VALUES ($1, $2, $3)",
        )
        .bind(guild)
        .bind(app)
        .bind(owner.id)
        .execute(pool)
        .await
        .unwrap();
        (bot.id, forum)
    }

    async fn message_count(pool: &PgPool, channel: Uuid) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM messages WHERE channel_id = $1")
            .bind(channel)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[sqlx::test]
    async fn bot_message_into_disabled_forum_is_rejected(pool: PgPool) {
        let (bot, forum) = bot_in_forum(&pool).await;
        let event = || BotClientEvent::MessageCreate {
            channel_id: forum,
            content: "hello".to_string(),
        };

        let off = state_with(pool.clone(), false).await;
        let err = handle_bot_event(event(), &off, bot).await.unwrap_err();
        assert_eq!(err, FEATURE_DISABLED_MESSAGE);
        assert_eq!(message_count(&pool, forum).await, 0);

        let on = state_with(pool.clone(), true).await;
        handle_bot_event(event(), &on, bot).await.expect("forum on");
        assert_eq!(message_count(&pool, forum).await, 1);
    }

    /// Sending needs the bot's own `VIEW_CHANNEL`: a channel hidden from
    /// `@everyone` refuses the bot (it would not receive its messages either).
    #[sqlx::test]
    async fn bot_cannot_send_into_hidden_channel(pool: PgPool) {
        let (bot, forum) = bot_in_forum(&pool).await;
        let everyone: Uuid = sqlx::query_scalar(
            "SELECT r.id FROM guild_roles r JOIN channels c ON c.guild_id = r.guild_id
             WHERE c.id = $1 AND r.is_default",
        )
        .bind(forum)
        .fetch_one(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO channel_overrides (id, channel_id, role_id, allow_permissions, deny_permissions)
             VALUES ($1, $2, $3, 0, $4)",
        )
        .bind(Uuid::now_v7())
        .bind(forum)
        .bind(everyone)
        .bind(crate::permissions::GuildPermissions::VIEW_CHANNEL.to_db())
        .execute(&pool)
        .await
        .unwrap();

        let state = state_with(pool.clone(), true).await;
        let err = handle_bot_event(
            BotClientEvent::MessageCreate {
                channel_id: forum,
                content: "hello".to_string(),
            },
            &state,
            bot,
        )
        .await
        .unwrap_err();
        assert_eq!(err, "Bot cannot send messages in this channel");
        assert_eq!(message_count(&pool, forum).await, 0);
    }

    #[sqlx::test]
    async fn bot_command_response_into_disabled_forum_is_rejected(pool: PgPool) {
        let (bot, forum) = bot_in_forum(&pool).await;
        let state = state_with(pool.clone(), false).await;

        let interaction_id = Uuid::new_v4();
        let owner_key = format!("interaction:{interaction_id}:owner");
        let context_key = format!("interaction:{interaction_id}:context");
        let context = serde_json::json!({
            "user_id": bot,
            "channel_id": forum,
            "command_name": "hi",
        });
        state
            .redis
            .set::<(), _, _>(&owner_key, bot.to_string(), None, None, false)
            .await
            .unwrap();
        state
            .redis
            .set::<(), _, _>(&context_key, context.to_string(), None, None, false)
            .await
            .unwrap();

        let err = handle_bot_event(
            BotClientEvent::CommandResponse {
                interaction_id,
                content: "visible to all".to_string(),
                ephemeral: false,
            },
            &state,
            bot,
        )
        .await
        .unwrap_err();
        assert_eq!(err, FEATURE_DISABLED_MESSAGE);
        assert_eq!(message_count(&pool, forum).await, 0);

        let _: () = state
            .redis
            .del((
                owner_key,
                context_key,
                format!("interaction:{interaction_id}:response"),
            ))
            .await
            .unwrap();
    }

    /// Owner and context keys of a fresh interaction of `bot` in `channel`.
    async fn seed_interaction(state: &AppState, bot: Uuid, channel: Uuid) -> (Uuid, [String; 3]) {
        let interaction_id = Uuid::new_v4();
        let keys = [
            format!("interaction:{interaction_id}:owner"),
            format!("interaction:{interaction_id}:context"),
            format!("interaction:{interaction_id}:response"),
        ];
        let context = serde_json::json!({
            "user_id": bot,
            "channel_id": channel,
            "command_name": "hi",
        });
        state
            .redis
            .set::<(), _, _>(&keys[0], bot.to_string(), None, None, false)
            .await
            .unwrap();
        state
            .redis
            .set::<(), _, _>(&keys[1], context.to_string(), None, None, false)
            .await
            .unwrap();
        (interaction_id, keys)
    }

    async fn respond(
        state: &AppState,
        bot: Uuid,
        interaction_id: Uuid,
        ephemeral: bool,
    ) -> Result<(), String> {
        handle_bot_event(
            BotClientEvent::CommandResponse {
                interaction_id,
                content: "answer".to_string(),
                ephemeral,
            },
            state,
            bot,
        )
        .await
    }

    async fn everyone_override(
        pool: &PgPool,
        channel: Uuid,
        deny: crate::permissions::GuildPermissions,
    ) {
        let everyone: Uuid = sqlx::query_scalar(
            "SELECT r.id FROM guild_roles r JOIN channels c ON c.guild_id = r.guild_id
             WHERE c.id = $1 AND r.is_default",
        )
        .bind(channel)
        .fetch_one(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO channel_overrides (id, channel_id, role_id, allow_permissions, deny_permissions)
             VALUES ($1, $2, $3, 0, $4)",
        )
        .bind(Uuid::now_v7())
        .bind(channel)
        .bind(everyone)
        .bind(deny.to_db())
        .execute(pool)
        .await
        .unwrap();
    }

    /// A visible command response is a message: it needs `SEND_MESSAGES`
    /// at response time. Nothing is stored or published when refused.
    #[sqlx::test]
    async fn command_response_without_send_is_rejected(pool: PgPool) {
        let (bot, forum) = bot_in_forum(&pool).await;
        everyone_override(
            &pool,
            forum,
            crate::permissions::GuildPermissions::SEND_MESSAGES,
        )
        .await;
        let state = state_with(pool.clone(), true).await;
        let (iid, keys) = seed_interaction(&state, bot, forum).await;

        let err = respond(&state, bot, iid, false).await.unwrap_err();
        assert_eq!(err, "Bot cannot send messages in this channel");
        assert_eq!(message_count(&pool, forum).await, 0);
        let stored: Option<String> = state.redis.get(&keys[2]).await.unwrap();
        assert!(stored.is_none(), "refused response was stored");

        // Ephemeral replies only need the bot to see the channel.
        respond(&state, bot, iid, true).await.expect("ephemeral ok");
        let _: () = state.redis.del(keys.to_vec()).await.unwrap();
    }

    /// After an uninstall, pending interactions are dead: neither a visible
    /// nor an ephemeral response goes through.
    #[sqlx::test]
    async fn command_response_after_uninstall_is_rejected(pool: PgPool) {
        let (bot, forum) = bot_in_forum(&pool).await;
        let state = state_with(pool.clone(), true).await;
        let (iid, keys) = seed_interaction(&state, bot, forum).await;
        sqlx::query(
            "DELETE FROM guild_bot_installations gbi USING bot_applications ba
             WHERE ba.id = gbi.application_id AND ba.bot_user_id = $1",
        )
        .bind(bot)
        .execute(&pool)
        .await
        .unwrap();

        for ephemeral in [false, true] {
            let err = respond(&state, bot, iid, ephemeral).await.unwrap_err();
            assert_eq!(err, "Bot cannot send messages in this channel");
        }
        assert_eq!(message_count(&pool, forum).await, 0);
        let _: () = state.redis.del(keys.to_vec()).await.unwrap();
    }

    /// The gateway forwards command and component interactions only for
    /// channels the bot can view; other events pass unchanged.
    #[sqlx::test]
    async fn interactions_for_hidden_channels_are_not_forwarded(pool: PgPool) {
        let (bot, forum) = bot_in_forum(&pool).await;
        let command = super::BotServerEvent::CommandInvoked {
            interaction_id: Uuid::new_v4(),
            command_name: "hi".to_string(),
            guild_id: None,
            channel_id: forum,
            user_id: bot,
            options: serde_json::json!({}),
        };
        let component = super::BotServerEvent::ComponentInvoked {
            interaction_id: Uuid::new_v4(),
            custom_id: "b".to_string(),
            message_id: Uuid::new_v4(),
            guild_id: None,
            channel_id: forum,
            user_id: bot,
            values: vec![],
        };
        assert!(super::bot_may_receive(&pool, bot, &command).await);
        assert!(super::bot_may_receive(&pool, bot, &component).await);

        everyone_override(
            &pool,
            forum,
            crate::permissions::GuildPermissions::VIEW_CHANNEL,
        )
        .await;
        assert!(!super::bot_may_receive(&pool, bot, &command).await);
        assert!(!super::bot_may_receive(&pool, bot, &component).await);
        let other = super::BotServerEvent::GuildLeft {
            guild_id: Uuid::new_v4(),
        };
        assert!(super::bot_may_receive(&pool, bot, &other).await);
    }
}
