package io.wolftown.kaiku.data.ws

import io.wolftown.kaiku.domain.model.UserStatus
import kotlinx.serialization.SerialName
import kotlinx.serialization.Serializable
import kotlinx.serialization.json.JsonObject

/**
 * All server-to-client WebSocket events.
 *
 * Wire format: `{"type": "event_name", ...fields}` with snake_case
 * type discriminator and snake_case field names.
 */
@Serializable
sealed class ServerEvent {

    // -- Connection -----------------------------------------------------------

    /**
     * The socket is authenticated and its server-side pub/sub is live.
     * [serverTime] (C2, RFC 3339 UTC) is the catch-up watermark; null on
     * servers that predate it.
     */
    @Serializable
    @SerialName("ready")
    data class Ready(val userId: String, val serverTime: String? = null) : ServerEvent()

    @Serializable
    @SerialName("pong")
    data object Pong : ServerEvent()

    /** Ack for a client `subscribe`: live events for [channelId] flow from here on. */
    @Serializable
    @SerialName("subscribed")
    data class Subscribed(val channelId: String) : ServerEvent()

    @Serializable
    @SerialName("unsubscribed")
    data class Unsubscribed(val channelId: String) : ServerEvent()

    @Serializable
    @SerialName("error")
    data class Error(val code: String, val message: String) : ServerEvent()

    // -- Messages -------------------------------------------------------------

    @Serializable
    @SerialName("message_new")
    data class MessageNew(val channelId: String, val message: JsonObject) : ServerEvent()

    @Serializable
    @SerialName("message_edit")
    data class MessageEdit(
        val channelId: String,
        val messageId: String,
        val content: String,
        val editedAt: String
    ) : ServerEvent()

    @Serializable
    @SerialName("message_delete")
    data class MessageDelete(val channelId: String, val messageId: String) : ServerEvent()

    @Serializable
    @SerialName("reaction_add")
    data class ReactionAdd(
        val channelId: String,
        val messageId: String,
        val userId: String,
        val emoji: String
    ) : ServerEvent()

    @Serializable
    @SerialName("reaction_remove")
    data class ReactionRemove(
        val channelId: String,
        val messageId: String,
        val userId: String,
        val emoji: String
    ) : ServerEvent()

    // -- Direct messages ------------------------------------------------------

    /**
     * A DM the user takes part in was created (C3). [channel] is exactly one
     * `GET /api/dm` element; decode it as
     * [io.wolftown.kaiku.domain.model.DmConversation]. Sockets open at creation
     * are already subscribed to it (without a `subscribed` ack).
     */
    @Serializable
    @SerialName("dm_created")
    data class DmCreated(val channel: JsonObject) : ServerEvent()

    /** This user blocked [userId] (on any of their devices): they can no longer be written to. */
    @Serializable
    @SerialName("user_blocked")
    data class UserBlocked(val userId: String) : ServerEvent()

    /** This user unblocked [userId]. */
    @Serializable
    @SerialName("user_unblocked")
    data class UserUnblocked(val userId: String) : ServerEvent()

    // -- Login hints (C26–C28): refetch, never act on a hint alone -------------

    /** C26: an enrolment this user issued changed (claimed, done, …). */
    @Serializable
    @SerialName("enrollment_updated")
    data class EnrollmentUpdated(val enrollmentId: String, val state: String = "") : ServerEvent()

    /** C26: a key device, passkey, TOTP or password of the account changed. */
    @Serializable
    @SerialName("authenticators_changed")
    data class AuthenticatorsChanged(val userId: String = "") : ServerEvent()

    /** C27: an account request the user is subject, contact or admin of changed. */
    @Serializable
    @SerialName("account_request_updated")
    data class AccountRequestUpdated(val requestId: String, val subjectId: String = "", val state: String = "") : ServerEvent()

    /** C28: a coalesced notice in the Kaiku DM was updated. */
    @Serializable
    @SerialName("security_notice_updated")
    data class SecurityNoticeUpdated(
        val channelId: String,
        val messageId: String,
        val securityNotice: io.wolftown.kaiku.domain.model.SecurityNotice,
    ) : ServerEvent()

    // -- Read sync ------------------------------------------------------------

    /** A guild channel was read in another session of this user. */
    @Serializable
    @SerialName("channel_read")
    data class ChannelRead(val channelId: String, val lastReadMessageId: String? = null) : ServerEvent()

    /** A DM was read in another session of this user. */
    @Serializable
    @SerialName("dm_read")
    data class DmRead(val channelId: String, val lastReadMessageId: String? = null) : ServerEvent()

    // -- Typing ---------------------------------------------------------------

    @Serializable
    @SerialName("typing_start")
    data class TypingStart(val channelId: String, val userId: String) : ServerEvent()

    @Serializable
    @SerialName("typing_stop")
    data class TypingStop(val channelId: String, val userId: String) : ServerEvent()

    // -- Presence -------------------------------------------------------------

    @Serializable
    @SerialName("presence_update")
    data class PresenceUpdate(val userId: String, val status: UserStatus) : ServerEvent()

    // -- Voice ----------------------------------------------------------------

    @Serializable
    @SerialName("voice_publisher_answer")
    data class VoicePublisherAnswer(val channelId: String, val sdp: String) : ServerEvent()

    @Serializable
    @SerialName("voice_subscriber_offer")
    data class VoiceSubscriberOffer(val channelId: String, val sdp: String) : ServerEvent()

    @Serializable
    @SerialName("voice_ice_candidate")
    data class VoiceIceCandidate(
        val channelId: String,
        val candidate: String,
        val pcType: String  // "publisher" or "subscriber"
    ) : ServerEvent()

    @Serializable
    @SerialName("voice_user_joined")
    data class VoiceUserJoined(
        val channelId: String,
        val userId: String,
        val username: String,
        val displayName: String
    ) : ServerEvent()

    @Serializable
    @SerialName("voice_user_left")
    data class VoiceUserLeft(val channelId: String, val userId: String) : ServerEvent()

    @Serializable
    @SerialName("voice_user_muted")
    data class VoiceUserMuted(val channelId: String, val userId: String) : ServerEvent()

    @Serializable
    @SerialName("voice_user_unmuted")
    data class VoiceUserUnmuted(val channelId: String, val userId: String) : ServerEvent()

    @Serializable
    @SerialName("voice_room_state")
    data class VoiceRoomState(
        val channelId: String,
        val participants: List<VoiceParticipant>,
        val screenShares: List<ScreenShareInfo> = emptyList()
    ) : ServerEvent()

    /**
     * A voice request failed. [channelId] is there exactly when this answers
     * a `voice_join` for that channel (servers before it was added never send it).
     */
    @Serializable
    @SerialName("voice_error")
    data class VoiceError(
        val code: String,
        val message: String,
        val channelId: String? = null,
    ) : ServerEvent()

    /**
     * C31: the server removed this socket's voice peer (kick, ban, lost
     * permission, deleted channel, same user joined elsewhere). [reason] is the
     * wire string; read it with [removedReason]. Fields the server omits fall
     * back to "kicked" / the current channel so a call is never left connected
     * to nothing.
     */
    @Serializable
    @SerialName("voice_removed")
    data class VoiceRemoved(
        val channelId: String? = null,
        // Nullable: a JSON `null` must not drop the event (unknown/missing = kicked).
        val reason: String? = null,
    ) : ServerEvent() {
        val removedReason: VoiceRemovedReason get() = VoiceRemovedReason.fromWire(reason)
    }

    // -- DM calls -------------------------------------------------------------
    //
    // Every call event carries the call's `call_id` (nil from very old
    // servers: then it is matched by channel only). They go to every device
    // of every DM participant, so a user's other devices see their own
    // answer or decline.

    /** A call rings this user (never sent to the caller). [initiatorName] is the caller's login name. */
    @Serializable
    @SerialName("incoming_call")
    data class IncomingCall(
        val channelId: String,
        val callId: String = "",
        val initiator: String,
        val initiatorName: String = "",
    ) : ServerEvent()

    /** The caller's own devices learn the call's id. */
    @Serializable
    @SerialName("call_started")
    data class CallStarted(
        val channelId: String,
        val callId: String = "",
        val initiator: String = "",
    ) : ServerEvent()

    /** [reason]: `cancelled`, `all_declined`, `no_answer`, `last_left`. */
    @Serializable
    @SerialName("call_ended")
    data class CallEnded(
        val channelId: String,
        val callId: String = "",
        val reason: String = "",
        val durationSecs: Long? = null,
    ) : ServerEvent()

    @Serializable
    @SerialName("call_participant_joined")
    data class CallParticipantJoined(
        val channelId: String,
        val callId: String = "",
        val userId: String,
        val username: String = "",
    ) : ServerEvent()

    @Serializable
    @SerialName("call_participant_left")
    data class CallParticipantLeft(
        val channelId: String,
        val callId: String = "",
        val userId: String,
    ) : ServerEvent()

    @Serializable
    @SerialName("call_declined")
    data class CallDeclined(
        val channelId: String,
        val callId: String = "",
        val userId: String,
    ) : ServerEvent()

    // -- Screen Share ---------------------------------------------------------

    @Serializable
    @SerialName("screen_share_started")
    data class ScreenShareStarted(
        val channelId: String,
        val userId: String,
        val streamId: String,
        val username: String,
        val sourceLabel: String,
        val hasAudio: Boolean,
        val quality: String,
        val startedAt: String
    ) : ServerEvent()

    @Serializable
    @SerialName("screen_share_stopped")
    data class ScreenShareStopped(
        val channelId: String,
        val userId: String,
        val streamId: String,
        val reason: String
    ) : ServerEvent()

    @Serializable
    @SerialName("voice_layer_changed")
    data class VoiceLayerChanged(
        val channelId: String,
        val sourceUserId: String,
        val trackSource: String,
        val activeLayer: String
    ) : ServerEvent()
}

/** Why the server removed us from a voice channel (C31). Unknown wire values are [Kicked]. */
enum class VoiceRemovedReason {
    Kicked, Banned, PermissionLost, ChannelDeleted, SessionReplaced;

    companion object {
        fun fromWire(reason: String?): VoiceRemovedReason = when (reason) {
            "banned" -> Banned
            "permission_lost" -> PermissionLost
            "channel_deleted" -> ChannelDeleted
            "session_replaced" -> SessionReplaced
            else -> Kicked
        }
    }
}

@Serializable
data class VoiceParticipant(
    val userId: String,
    val username: String? = null,
    val displayName: String? = null,
    val muted: Boolean = false,
    val screenSharing: Boolean = false,
    val webcamActive: Boolean = false
)

@Serializable
data class ScreenShareInfo(
    val streamId: String,
    val userId: String,
    val username: String = "",
    val sourceLabel: String = "",
    val hasAudio: Boolean = false,
    val quality: String = "medium",
    val startedAt: String = ""
)
