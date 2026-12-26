package io.wolftown.kaiku.data.voice

import androidx.annotation.StringRes
import io.wolftown.kaiku.R

/**
 * Why the server refused a `voice_join` for good: asking again gets the same
 * answer. [message] is the line shown for it.
 */
enum class VoiceJoinRefusal(private val code: String, @get:StringRes val message: Int) {
    ChannelFull("CHANNEL_FULL", R.string.voice_refused_channel_full),
    NoPermission("UNAUTHORIZED", R.string.voice_refused_no_permission),

    /** The server gives no reason here, so the text names none either. */
    CannotJoin("JOIN_REFUSED", R.string.voice_refused_cannot_join),
    ChannelGone("CHANNEL_NOT_FOUND", R.string.voice_refused_channel_gone),
    ;

    companion object {
        /** The refusal a `voice_error` code stands for, or null if the code is no final answer to a join. */
        fun fromCode(code: String): VoiceJoinRefusal? = entries.find { it.code == code }
    }
}

/** A join ended because the server refused it before the join was set up. */
class VoiceJoinRefusedException(val refusal: VoiceJoinRefusal) : Exception("voice join refused: $refusal")
