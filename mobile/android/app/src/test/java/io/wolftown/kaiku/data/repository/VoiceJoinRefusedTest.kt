package io.wolftown.kaiku.data.repository

import io.wolftown.kaiku.data.call.CallVoiceEnd
import io.wolftown.kaiku.data.call.VoiceEnd
import io.wolftown.kaiku.data.voice.IceTrouble
import io.wolftown.kaiku.data.voice.RejoinVerdict
import io.wolftown.kaiku.data.voice.VoiceEndNotice
import io.wolftown.kaiku.data.voice.VoiceJoinRefusal
import io.wolftown.kaiku.data.voice.VoiceJoinRefusedException
import io.wolftown.kaiku.data.voice.VoiceLinkState
import io.wolftown.kaiku.data.ws.ServerEvent
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.async
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.UnconfinedTestDispatcher
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * A `voice_error` that names a channel answers the `voice_join` for it. A
 * final one ends the session of that channel at once, whichever attempt it
 * was; a temporary one leaves the retries as they are. An error for another
 * channel changes nothing, and one without a channel ends nothing.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class VoiceJoinRefusedTest {

    private val finalCodes = mapOf(
        "CHANNEL_FULL" to VoiceJoinRefusal.ChannelFull,
        "UNAUTHORIZED" to VoiceJoinRefusal.NoPermission,
        "JOIN_REFUSED" to VoiceJoinRefusal.CannotJoin,
        "CHANNEL_NOT_FOUND" to VoiceJoinRefusal.ChannelGone,
    )
    private val temporaryCodes = listOf("RATE_LIMITED", "INTERNAL_ERROR", "DATABASE_ERROR", "WEBRTC_ERROR")

    /** The server sends an error; [channel] is only there on the answer to a `voice_join`. */
    private fun TestScope.refuse(rig: VoiceRig, code: String, channel: String?) {
        rig.events.tryEmit(ServerEvent.VoiceError(code = code, message = "from the server", channelId = channel))
        runCurrent()
    }

    /**
     * Nothing of the session is left, [wire] is all that went out for the
     * seats, and nothing starts the session again.
     */
    private fun TestScope.assertOverForGood(rig: VoiceRig, wire: List<String>) {
        assertEquals(null, rig.repository.currentChannelId.value)
        assertEquals(null, rig.repository.current.value)
        assertEquals(VoiceLinkState.Stable, rig.repository.linkState.value)
        val lastInstall = maxOf(rig.log.lastIndexOf("sub"), rig.log.lastIndexOf("pub"))
        assertTrue("connections not closed: ${rig.log}", rig.log.lastIndexOf("close") > lastInstall)
        assertTrue("audio focus not released: ${rig.log}", "audio:abandon" in rig.log)
        assertTrue("call service not stopped: ${rig.log}", "service:stop" in rig.log)
        assertEquals(wire, rig.joinsAndLeaves())
        val sent = rig.socket.frames.size
        advanceTimeBy(180_000); runCurrent()
        assertEquals("frames after the end: ${rig.log}", sent, rig.socket.frames.size)
        assertEquals("the server still holds a seat: ${rig.log}", null, rig.server.peer)
        assertEquals(null, rig.repository.error.value)
        rig.assertNoCallNotification()
    }

    private fun assertRefused(rig: VoiceRig, channel: String, refusal: VoiceJoinRefusal) {
        assertEquals(VoiceEndNotice.JoinRefused(channel, refusal), rig.repository.endNotice.value)
        assertFalse(rig.repository.endNotice.value!!.canRejoin)
    }

    @Test
    fun `each final answer ends the first join at once and has its own line of text`() {
        for ((code, refusal) in finalCodes) rigTest { rig ->
            rig.server.refusal = code
            rig.socket.ready()
            rig.repository.startJoin("ch-1")
            runCurrent() // no time passes

            assertRefused(rig, "ch-1", refusal)
            // The leave gives back a seat a later join may have got meanwhile.
            assertOverForGood(rig, listOf("join:ch-1", "leave:ch-1"))
        }
        assertEquals(finalCodes.size, finalCodes.values.map { it.message }.toSet().size)
    }

    @Test
    fun `the errors for the requests sent right after a refused join show nothing more`() = rigTest { rig ->
        rig.server.silent = true
        rig.socket.ready()
        rig.repository.startJoin("ch-1")
        runCurrent()
        // Every text on the way: the teardown clears the last one.
        val shown = mutableListOf<Int?>()
        backgroundScope.launch(UnconfinedTestDispatcher(testScheduler)) { rig.repository.error.collect { shown += it } }

        // Both answers arrive together: no seat, so the offer behind the join fails as well.
        rig.events.tryEmit(ServerEvent.VoiceError("CHANNEL_FULL", "from the server", channelId = "ch-1"))
        rig.events.tryEmit(ServerEvent.VoiceError("PARTICIPANT_NOT_FOUND", "from the server"))
        runCurrent()

        assertRefused(rig, "ch-1", VoiceJoinRefusal.ChannelFull)
        assertOverForGood(rig, listOf("join:ch-1", "leave:ch-1"))
        assertEquals(listOf<Int?>(null), shown)
    }

    @Test
    fun `the channel can be joined again after a refusal`() = rigTest { rig ->
        rig.server.refusal = "CHANNEL_FULL"
        rig.socket.ready()
        rig.repository.startJoin(rig.channel)
        runCurrent()
        assertEquals(null, rig.repository.currentChannelId.value)

        rig.server.refusal = null
        rig.joinAndConnectFirst()
        assertEquals(null, rig.repository.endNotice.value)
    }

    @Test
    fun `a temporary answer to the first join leaves it to its own time limit`() {
        for (code in temporaryCodes) rigTest { rig ->
            rig.server.refusal = code
            rig.socket.ready()
            rig.repository.startJoin(rig.channel)
            advanceTimeBy(5_000); runCurrent()
            assertEquals(rig.channel, rig.repository.currentChannelId.value)
            assertEquals(null, rig.repository.endNotice.value)

            advanceTimeBy(20_000); runCurrent()
            rig.assertGaveUp(neverConnected = true) // with "Rejoin"
        }
    }

    @Test
    fun `a temporary answer to an automatic rejoin keeps the retries, a final one ends them`() {
        for (code in temporaryCodes) rigTest { rig ->
            rig.joinAndConnect()
            rig.server.refusal = code
            rig.socket.drop(); runCurrent()
            rig.socket.ready(); runCurrent()
            advanceTimeBy(1_000); runCurrent()
            assertEquals(2, rig.joins().size)
            assertEquals(rig.channel, rig.repository.currentChannelId.value)
            assertEquals(null, rig.repository.endNotice.value)

            rig.server.refusal = "CHANNEL_FULL"
            advanceTimeBy(5_000); runCurrent()
            assertRefused(rig, "ch-1", VoiceJoinRefusal.ChannelFull)
            assertOverForGood(rig, listOf("join:ch-1", "join:ch-1", "join:ch-1", "leave:ch-1"))
        }
    }

    @Test
    fun `an error without a channel does not end the session`() {
        for (code in finalCodes.keys) rigTest { rig ->
            // While joining: an older server, or another request.
            rig.mediaConnects = false
            rig.socket.ready()
            rig.repository.startJoin(rig.channel)
            runCurrent()
            refuse(rig, code, channel = null)
            assertEquals(rig.channel, rig.repository.currentChannelId.value)
            assertEquals(null, rig.repository.endNotice.value)

            rig.connectPublisher(); runCurrent()
            refuse(rig, code, channel = null)
            advanceTimeBy(60_000); runCurrent()
            rig.repository.clearError()
            rig.assertCallUp(joins = listOf(1L))
        }
    }

    @Test
    fun `a final answer to an automatic rejoin ends it without another attempt`() = rigTest { rig ->
        rig.joinAndConnect()
        rig.server.refusal = "CHANNEL_FULL"
        rig.socket.drop(); runCurrent()
        rig.socket.ready(); runCurrent()
        advanceTimeBy(1_000); runCurrent()

        assertRefused(rig, "ch-1", VoiceJoinRefusal.ChannelFull)
        assertOverForGood(rig, listOf("join:ch-1", "join:ch-1", "leave:ch-1"))
    }

    @Test
    fun `a refused rejoin on the same socket gives the old seat back`() = rigTest { rig ->
        rig.joinAndConnect()
        rig.server.refusal = "JOIN_REFUSED"
        rig.iceTrouble(IceTrouble.Failed)
        advanceTimeBy(1_000); runCurrent()

        assertRefused(rig, "ch-1", VoiceJoinRefusal.CannotJoin)
        assertOverForGood(rig, listOf("join:ch-1", "join:ch-1", "leave:ch-1"))
    }

    @Test
    fun `the late refusal of an earlier join gives back the seat a newer join of the channel got`() = rigTest { rig ->
        rig.server.silent = true
        rig.socket.ready()
        rig.repository.startJoin("ch-1")
        runCurrent()
        rig.repository.leaveInBackground()
        runCurrent()
        rig.server.silent = false
        rig.mediaConnects = false
        rig.repository.startJoin("ch-1")
        runCurrent()
        assertEquals(1L, rig.server.peer)

        refuse(rig, "CHANNEL_FULL", "ch-1")
        assertRefused(rig, "ch-1", VoiceJoinRefusal.ChannelFull)
        assertOverForGood(rig, listOf("join:ch-1", "leave:ch-1", "join:ch-1", "leave:ch-1"))
    }

    @Test
    fun `left one channel for another before the answer, the refusal of the other ends it at once`() = rigTest { rig ->
        rig.server.silent = true
        rig.socket.ready()
        rig.repository.startJoin("ch-1")
        runCurrent()
        rig.repository.startJoin("ch-2")
        runCurrent()
        assertEquals(listOf("join:ch-1", "leave:ch-1", "join:ch-2"), rig.joinsAndLeaves())

        refuse(rig, "CHANNEL_FULL", "ch-2") // ch-1 never gets an answer
        assertRefused(rig, "ch-2", VoiceJoinRefusal.ChannelFull)
        assertOverForGood(rig, listOf("join:ch-1", "leave:ch-1", "join:ch-2", "leave:ch-2"))
    }

    @Test
    fun `a refusal for another channel changes nothing`() = rigTest { rig ->
        rig.server.silent = true
        rig.socket.ready()
        rig.repository.startJoin("ch-2")
        runCurrent()
        rig.server.silent = false
        rig.mediaConnects = false
        rig.repository.startJoin("ch-1")
        runCurrent()

        refuse(rig, "CHANNEL_FULL", "ch-2") // late, while ch-1 still connects
        refuse(rig, "RATE_LIMITED", "ch-2")
        assertEquals("ch-1", rig.repository.currentChannelId.value)
        rig.connectPublisher(); runCurrent()
        refuse(rig, "CHANNEL_FULL", "ch-2")
        advanceTimeBy(60_000); runCurrent()

        assertEquals("ch-1", rig.repository.currentChannelId.value)
        assertTrue(rig.repository.isConnected.value)
        assertEquals(null, rig.repository.endNotice.value)
        assertEquals(null, rig.repository.error.value)
        assertEquals(listOf("join:ch-2", "leave:ch-2", "join:ch-1"), rig.joinsAndLeaves())
    }

    @Test
    fun `the answer to a join that was left says nothing while no session is open`() = rigTest { rig ->
        rig.server.silent = true
        rig.socket.ready()
        rig.repository.startJoin("ch-1")
        runCurrent()
        rig.repository.leaveInBackground()
        runCurrent()
        refuse(rig, "CHANNEL_FULL", "ch-1")
        assertEquals(null, rig.repository.endNotice.value)
        assertEquals(null, rig.repository.error.value)
    }

    @Test
    fun `a refused call ends through the call layer, with the call's tag`() = rigTest { rig ->
        val ends = mutableListOf<CallVoiceEnd>()
        val listening = backgroundScope.launch(start = CoroutineStart.UNDISPATCHED) {
            rig.repository.callEnds.collect { ends += it }
        }
        rig.server.refusal = "JOIN_REFUSED"
        rig.socket.ready()
        val joining = async {
            runCatching {
                rig.repository.joinCall("dm-1", VoiceRepository.CallSession({ RejoinVerdict.Allowed }, "Anna", tag = 7L))
            }
        }
        runCurrent()

        assertTrue(joining.await().isSuccess)
        assertEquals(listOf(CallVoiceEnd(7L, VoiceEnd.JoinRefused(VoiceJoinRefusal.CannotJoin))), ends)
        assertEquals("a call shows its end itself", null, rig.repository.endNotice.value)
        assertOverForGood(rig, listOf("join:dm-1", "leave:dm-1"))
        listening.cancel()
    }

    @Test
    fun `refused before the join was set up, the caller of the join hears the reason`() = rigTest { rig ->
        rig.server.silent = true
        rig.socket.ready()
        rig.at("join:sent") {
            rig.repository.handleServerEventNow(
                rig.channel,
                ServerEvent.VoiceError(code = "CHANNEL_FULL", message = "", channelId = rig.channel),
            )
        }
        val joining = async { runCatching { rig.repository.joinChannel(rig.channel) } }
        runCurrent()

        val failure = joining.await().exceptionOrNull()
        assertEquals(VoiceJoinRefusal.ChannelFull, (failure as VoiceJoinRefusedException).refusal)
        assertFalse("no connection after the refusal: ${rig.log}", "pub" in rig.log)
        assertOverForGood(rig, listOf("join:ch-1", "leave:ch-1"))
    }
}
