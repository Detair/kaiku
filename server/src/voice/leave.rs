//! Removing a user from a voice room.
//!
//! Shared by the explicit `VoiceLeave` event, WebSocket close and the
//! stale-peer reaper, so every path has the same side effects: screen share
//! and webcam stop broadcasts, session finalization, rate-limit cleanup,
//! `VoiceUserLeft`, empty-room cleanup and ending the DM call of a room whose
//! last peer left.

use std::sync::Arc;

use sqlx::PgPool;
use tokio::sync::mpsc;
use tracing::{error, info, warn};
use uuid::Uuid;

use super::error::VoiceError;
use super::metrics::{finalize_session, get_guild_id};
use super::peer::Peer;
use super::screen_share::ScreenShareLimiter;
use super::sfu::SfuServer;
use crate::ws::{OutboundMsg, ServerEvent};

/// Remove `user_id` from the voice room of `channel_id`.
///
/// Does not check channel access: leaving is always allowed.
///
/// With `expected_session = Some(s)` only the peer of session `s` is removed;
/// if the user has no peer in the room or a different (newer) session, nothing
/// happens and `Ok(false)` is returned. With `None` the call behaves like an
/// explicit leave and fails with [`VoiceError::RoomNotFound`] if the room does
/// not exist.
///
/// Returns whether a peer was removed.
pub async fn leave_voice_internal(
    sfu: &Arc<SfuServer>,
    pool: &PgPool,
    user_id: Uuid,
    channel_id: Uuid,
    screen_share_limiter: Option<&ScreenShareLimiter>,
    expected_session: Option<Uuid>,
) -> Result<bool, VoiceError> {
    crate::ws::test_hooks::before_voice_leave(user_id).await;
    let Some(room) = sfu.get_room(channel_id).await else {
        return match expected_session {
            Some(_) => Ok(false),
            None => Err(VoiceError::RoomNotFound(channel_id)),
        };
    };

    // A session-bound leave removes the peer first, atomically with the
    // session check, so a newer session's screen shares and webcam stay.
    // A session-bound leave takes the seat together with its screen shares
    // and webcam in one step under the room lock, so a seat the user takes
    // right afterwards keeps its own.
    let (session_peer, seat_media) = match expected_session {
        Some(session_id) => match room.remove_seat_if_session(user_id, session_id).await {
            Some(seat) => (Some(seat.peer), Some((seat.screen_shares, seat.webcam))),
            None => return Ok(false),
        },
        None => (None, None),
    };

    // In the same step as the seat: a leave cut off below (the socket's task
    // ends, the server stops) has recorded the session.
    if let Some(peer) = &session_peer {
        end_session_records(pool, peer);
    }

    crate::ws::test_hooks::voice_step(user_id, "leave").await;

    // Remove all screen shares for this user
    let (removed_shares, had_webcam) = match seat_media {
        Some((shares, webcam)) => (shares, webcam.is_some()),
        None => (
            room.remove_user_screen_shares(user_id).await,
            room.remove_webcam(user_id).await.is_some(),
        ),
    };
    if !removed_shares.is_empty() {
        if let Some(limiter) = screen_share_limiter {
            limiter
                .release(
                    &room.share_counter,
                    &room.held_share_slots,
                    removed_shares.len(),
                )
                .await;
        } else {
            warn!("Screen share limiter unavailable during leave — counter not decremented");
        }

        for share in &removed_shares {
            room.announce_stopped(
                ServerEvent::ScreenShareStopped {
                    channel_id,
                    user_id,
                    stream_id: share.stream_id,
                    reason: "disconnected".to_string(),
                },
                false,
            )
            .await;
        }
    }

    // The stops are not sent when the user's webcam or that share is live
    // again by now (a new seat's, already announced): see
    // `Room::announce_stopped`.
    if had_webcam {
        room.announce_stopped(
            ServerEvent::WebcamStopped {
                channel_id,
                user_id,
                reason: "disconnected".to_string(),
            },
            false,
        )
        .await;
    }

    // Remove peer from room
    let removed_peer = if session_peer.is_some() {
        session_peer
    } else {
        let peer = room.remove_peer(user_id).await;
        if let Some(peer) = &peer {
            end_session_records(pool, peer);
        }
        peer
    };
    let removed = removed_peer.is_some();
    let removed_connected_at = removed_peer.as_ref().map(|p| p.connected_at);
    if let Some(peer) = removed_peer {
        // Its tracks leave every other participant's connection.
        room.detach_media(&peer).await;

        // Close the peer connection
        peer.close().await;
    }

    // Only announce a departure that actually happened, and only while the
    // user is not seated again (decided when it is said: a new seat may have
    // been taken during the steps above). The user's rate-limit buckets are
    // freed in the same step, so a live seat keeps its limits.
    if removed {
        let limiter = sfu.voice_rate_limiter();
        room.announce_departure(
            user_id,
            ServerEvent::VoiceUserLeft {
                channel_id,
                user_id,
            },
            || limiter.forget_peer(user_id),
        )
        .await;
    }

    // The last peer of a DM room left: its call is over.
    if let (Some(connected_at), Some(redis)) = (removed_connected_at, sfu.call_redis()) {
        if room.is_empty().await {
            let calls = super::call_service::CallService::new(redis.clone(), pool.clone())
                .with_push(sfu.call_push().cloned());
            if let Err(e) =
                super::call_service::last_voice_peer_left(&calls, channel_id, user_id, connected_at)
                    .await
            {
                warn!(channel_id = %channel_id, error = %e, "Failed to end DM call after last peer left");
            }
        }
    }

    crate::ws::test_hooks::voice_step(user_id, "room_cleanup").await;
    sfu.cleanup_room_if_empty(channel_id).await;

    info!(
        user_id = %user_id,
        channel_id = %channel_id,
        "User left voice channel"
    );

    Ok(removed)
}

/// Record the end of `peer`'s voice session: the duration metric now, the
/// session row in the background (with retries).
pub(super) fn end_session_records(pool: &PgPool, peer: &Peer) {
    let duration_s = (chrono::Utc::now() - peer.connected_at)
        .num_milliseconds()
        .max(0) as f64
        / 1000.0;
    crate::observability::metrics::record_voice_session_end(duration_s);

    let pool = pool.clone();
    let user_id = peer.user_id;
    let channel_id = peer.channel_id;
    let session_id = peer.session_id;
    let connected_at = peer.connected_at;
    crate::shutdown::spawn_follow_up(async move {
        // Retry with exponential backoff (3 attempts: 100ms, 200ms, 400ms)
        const MAX_RETRIES: u32 = 3;
        let guild_id = get_guild_id(&pool, channel_id).await;
        let mut delay = std::time::Duration::from_millis(100);

        for attempt in 1..=MAX_RETRIES {
            match finalize_session(
                &pool,
                user_id,
                session_id,
                channel_id,
                guild_id,
                connected_at,
            )
            .await
            {
                Ok(()) => {
                    if attempt > 1 {
                        info!(
                            user_id = %user_id,
                            session_id = %session_id,
                            attempt = attempt,
                            "Session finalized after retry"
                        );
                    }
                    return;
                }
                Err(e) if attempt < MAX_RETRIES => {
                    warn!(
                        user_id = %user_id,
                        session_id = %session_id,
                        attempt = attempt,
                        error = %e,
                        "Failed to finalize session, retrying in {:?}",
                        delay
                    );
                    tokio::time::sleep(delay).await;
                    delay *= 2; // Exponential backoff
                }
                Err(e) => {
                    error!(
                        user_id = %user_id,
                        session_id = %session_id,
                        "Failed to finalize session after {} attempts: {}",
                        MAX_RETRIES,
                        e
                    );
                    // Session data is lost - this should trigger an alert in production
                }
            }
        }
    });
}

/// Remove every peer from every room (server shutdown).
///
/// Uses the normal leave path: the others in each room get `voice_user_left`
/// while their sockets are still open, sessions are finalized and DM calls
/// end. Returns how many peers were removed.
pub async fn leave_all(
    sfu: &Arc<SfuServer>,
    pool: &PgPool,
    screen_share_limiter: Option<&ScreenShareLimiter>,
) -> usize {
    let mut removed = 0;
    for room in sfu.rooms_snapshot().await {
        let peers: Vec<(Uuid, Uuid)> = room
            .peers
            .read()
            .await
            .values()
            .map(|p| (p.user_id, p.session_id))
            .collect();
        for (user_id, session_id) in peers {
            match leave_voice_internal(
                sfu,
                pool,
                user_id,
                room.channel_id,
                screen_share_limiter,
                Some(session_id),
            )
            .await
            {
                Ok(true) => removed += 1,
                Ok(false) => {}
                Err(e) => warn!(user_id = %user_id, error = %e, "Voice leave on shutdown failed"),
            }
        }
    }
    removed
}

/// Remove every voice seat that belongs to a closing WebSocket.
///
/// Only seats whose signaling queue is `tx` are removed, so closing one of
/// several sockets of the same user does not end a call running on another.
/// A socket may hold seats in several rooms; each is removed with its own
/// session, side by side, so a seat whose connection is slow to close keeps
/// no other seat of the socket in its room. Errors are logged; socket
/// cleanup always continues.
pub async fn leave_voice_on_socket_close(
    sfu: &Arc<SfuServer>,
    pool: &PgPool,
    user_id: Uuid,
    tx: &mpsc::Sender<OutboundMsg>,
    limiter: Option<&ScreenShareLimiter>,
) {
    let seats = sfu.find_peers_owned_by(user_id, tx).await;
    futures::future::join_all(
        seats
            .into_iter()
            .map(|(channel_id, session_id)| async move {
                info!(
                    user_id = %user_id,
                    channel_id = %channel_id,
                    "Removing voice peer of closed socket"
                );
                if let Err(e) =
                    leave_voice_internal(sfu, pool, user_id, channel_id, limiter, Some(session_id))
                        .await
                {
                    warn!(
                        user_id = %user_id,
                        channel_id = %channel_id,
                        error = %e,
                        "Failed to remove voice peer on socket close"
                    );
                }
            }),
    )
    .await;
}
