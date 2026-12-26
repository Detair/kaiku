package io.wolftown.kaiku.data.voice

/**
 * Which `voice_join` a server answer belongs to.
 *
 * The server answers every `voice_join` exactly once, on the socket that
 * carried it and in the order the joins were sent: with the room state (the
 * seat is there) or with a `voice_error`. A `voice_error` names no channel
 * and no session, so this keeps the joins that are still unanswered, oldest
 * first; an answer always belongs to the oldest one it can be for. That way
 * the late refusal of a join that was left meanwhile is never taken for the
 * refusal of a newer one.
 *
 * [S] is the voice session a join belongs to. Not thread-safe: the owner
 * guards it, in one step with the send.
 */
internal class OpenJoins<S : Any> {
    private class Join<S>(val session: S, val channelId: String, val socket: Long)

    /** The join of [session] was answered with an error; [refusal] is null for a temporary one. */
    class Answer<S>(val session: S, val refusal: VoiceJoinRefusal?)

    private val open = ArrayDeque<Join<S>>()

    /** The `voice_join` of [session] is about to go out on [socket]; other sockets owe nothing any more. */
    fun sending(session: S, channelId: String, socket: Long) {
        open.removeAll { it.socket != socket }
        open.addLast(Join(session, channelId, socket))
    }

    /** The join announced last ([sending]) did not go out. */
    fun notSent() {
        open.removeLastOrNull()
    }

    /** The room state of [channelId] arrived: the oldest join of that channel has its seat. */
    fun seated(channelId: String) = answeredThrough(open.indexOfFirst { it.channelId == channelId })

    /** The media of [session] is connected, which takes a seat: its joins are answered. */
    fun connected(session: S) = answeredThrough(open.indexOfLast { it.session === session })

    /** A `voice_error` arrived: the join it answers, or null if it is no answer to a join. */
    fun failed(code: String, message: String): Answer<S>? {
        val refusal = VoiceJoinRefusal.fromCode(code)
        // The rate limit names the request it is about.
        val temporary = code in TEMPORARY_CODES && OTHER_REQUESTS.none { it in message }
        if (refusal == null && !temporary) return null
        return open.removeFirstOrNull()?.let { Answer(it.session, refusal) }
    }

    /** The answers come in order: with this join, every older one is settled. */
    private fun answeredThrough(index: Int) = repeat(index + 1) { open.removeFirst() }

    private companion object {
        /**
         * Answers to a join that a later attempt may not get. Codes that can
         * also answer an offer or a candidate of a seated session
         * (`WEBRTC_ERROR`, `ROOM_NOT_FOUND`) are not listed: taking such an
         * error for the answer to a join would hand that join's real answer
         * to the join after it.
         */
        val TEMPORARY_CODES = setOf("RATE_LIMITED", "INTERNAL_ERROR", "DATABASE_ERROR")
        val OTHER_REQUESTS = listOf("voice_stats", "media_start")
    }
}
