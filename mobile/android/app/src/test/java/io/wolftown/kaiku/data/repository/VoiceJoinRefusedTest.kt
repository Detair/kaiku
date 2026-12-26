package io.wolftown.kaiku.data.repository

import io.wolftown.kaiku.data.call.CallVoiceEnd
import io.wolftown.kaiku.data.call.VoiceEnd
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
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * The server answers a `voice_join` with a `voice_error`. A final answer to
 * the open join ends the session at once; a temporary one leaves the retries
 * as they are; and an answer that belongs to an older join, or to no join at
 * all, changes nothing.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class VoiceJoinRefusedTest {

    private fun error(code: String, message: String = "") = ServerEvent.VoiceError(code = code, message = message)

    /** Nothing of the session is left, nothing was sent back, and nothing starts it again. */
    private fun TestScope.assertOverForGood(rig: VoiceRig, joins: Int) {
        assertEquals(null, rig.repository.currentChannelId.value)
        assertEquals(null, rig.repository.current.value)
        assertEquals(VoiceLinkState.Stable, rig.repository.linkState.value)
        val lastInstall = maxOf(rig.log.lastIndexOf("sub"), rig.log.lastIndexOf("pub"))
        assertTrue("connections not closed: ${rig.log}", rig.log.lastIndexOf("close") > lastInstall)
        assertTrue("audio focus not released: ${rig.log}", "audio:abandon" in rig.log)
        assertTrue("call service not stopped: ${rig.log}", "service:stop" in rig.log)
        val sent = rig.socket.frames.size
        advanceTimeBy(180_000); runCurrent()
        assertEquals("frames after the end: ${rig.log}", sent, rig.socket.frames.size)
        assertEquals("voice_join frames: ${rig.log}", joins, rig.joins().size)
        assertEquals(null, rig.repository.error.value)
        rig.assertNoCallNotification()
    }

    @Test
    fun `each final answer ends the first join at once and has its own line of text`() {
        val answers = mapOf(
            "CHANNEL_FULL" to VoiceJoinRefusal.ChannelFull,
            "UNAUTHORIZED" to VoiceJoinRefusal.NoPermission,
            "JOIN_REFUSED" to VoiceJoinRefusal.CannotJoin,
            "CHANNEL_NOT_FOUND" to VoiceJoinRefusal.ChannelGone,
        )
        for ((code, refusal) in answers) rigTest { rig ->
            rig.server.refusal = code
            rig.socket.ready()
            rig.repository.startJoin(rig.channel)
            runCurrent() // no time passes

            assertEquals(VoiceEndNotice.JoinRefused(rig.channel, refusal), rig.repository.endNotice.value)
            assertFalse(rig.repository.endNotice.value!!.canRejoin)
            assertOverForGood(rig, joins = 1)
            assertFalse("there is no seat to leave: ${rig.log}", rig.log.any { it.startsWith("send:VoiceLeave") })
        }
        assertEquals(answers.size, answers.values.map { it.message }.toSet().size)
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
        for (code in listOf("RATE_LIMITED", "INTERNAL_ERROR", "DATABASE_ERROR")) rigTest { rig ->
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
        for (code in listOf("RATE_LIMITED", "INTERNAL_ERROR", "DATABASE_ERROR")) rigTest { rig ->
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
            assertEquals(VoiceEndNotice.JoinRefused(rig.channel, VoiceJoinRefusal.ChannelFull), rig.repository.endNotice.value)
            assertOverForGood(rig, joins = 3)
        }
    }

    @Test
    fun `the same codes change nothing once the call is up`() = rigTest { rig ->
        rig.joinAndConnect()
        for (code in listOf("UNAUTHORIZED", "CHANNEL_FULL", "JOIN_REFUSED", "CHANNEL_NOT_FOUND")) {
            rig.events.tryEmit(error(code))
        }
        runCurrent()
        advanceTimeBy(60_000); runCurrent()
        rig.repository.clearError()
        rig.assertCallUp(joins = listOf(1L))
    }

    @Test
    fun `the room state is the seat, also while the media still connects`() = rigTest { rig ->
        rig.mediaConnects = false
        rig.socket.ready()
        rig.repository.startJoin(rig.channel)
        runCurrent()
        rig.events.tryEmit(ServerEvent.VoiceRoomState(channelId = rig.channel, participants = emptyList()))
        rig.events.tryEmit(error("UNAUTHORIZED"))
        runCurrent()
        assertEquals(rig.channel, rig.repository.currentChannelId.value)
        assertEquals(null, rig.repository.endNotice.value)

        rig.connectPublisher(); runCurrent()
        assertTrue(rig.repository.isConnected.value)
    }

    @Test
    fun `a final answer to an automatic rejoin ends it without another attempt`() = rigTest { rig ->
        rig.joinAndConnect()
        rig.server.refusal = "CHANNEL_FULL"
        rig.socket.drop(); runCurrent()
        rig.socket.ready(); runCurrent()
        advanceTimeBy(1_000); runCurrent()

        assertEquals(VoiceEndNotice.JoinRefused(rig.channel, VoiceJoinRefusal.ChannelFull), rig.repository.endNotice.value)
        assertOverForGood(rig, joins = 2)
    }

    @Test
    fun `the late answer to a join that was left does not end the session after it`() = rigTest { rig ->
        rig.server.silent = true
        rig.socket.ready()
        rig.repository.startJoin("ch-1")
        runCurrent()
        rig.repository.startJoin("ch-2") // before ch-1 was answered
        runCurrent()
        assertEquals(listOf("join:ch-1", "leave:ch-1", "join:ch-2"), rig.joinsAndLeaves())

        rig.events.tryEmit(error("CHANNEL_FULL")) // ch-1's answer
        runCurrent()
        assertEquals("ch-2", rig.repository.currentChannelId.value)
        assertEquals(null, rig.repository.endNotice.value)
        assertEquals(null, rig.repository.error.value)

        rig.events.tryEmit(error("UNAUTHORIZED")) // its own
        runCurrent()
        assertEquals(VoiceEndNotice.JoinRefused("ch-2", VoiceJoinRefusal.NoPermission), rig.repository.endNotice.value)
        assertOverForGood(rig, joins = 2)
    }

    @Test
    fun `an answer that arrives while no session is open is still the older join's`() = rigTest { rig ->
        rig.server.silent = true
        rig.socket.ready()
        rig.repository.startJoin("ch-1")
        runCurrent()
        rig.repository.leaveInBackground()
        runCurrent()
        rig.events.tryEmit(error("CHANNEL_FULL"))
        runCurrent()
        assertEquals(null, rig.repository.endNotice.value)
        assertEquals(null, rig.repository.error.value)

        rig.repository.startJoin("ch-2")
        runCurrent()
        rig.events.tryEmit(error("CHANNEL_FULL"))
        runCurrent()
        assertEquals(VoiceEndNotice.JoinRefused("ch-2", VoiceJoinRefusal.ChannelFull), rig.repository.endNotice.value)
        assertOverForGood(rig, joins = 2)
    }

    @Test
    fun `a join whose socket is gone is not answered any more`() = rigTest { rig ->
        rig.server.silent = true
        rig.socket.ready()
        rig.repository.startJoin(rig.channel)
        runCurrent()
        rig.socket.drop(); runCurrent()
        rig.socket.ready(); runCurrent()
        advanceTimeBy(1_000); runCurrent()
        assertEquals(listOf(1L, 2L), rig.joins())

        rig.events.tryEmit(error("CHANNEL_FULL")) // the only answer owed: the second join's
        runCurrent()
        assertOverForGood(rig, joins = 2)
    }

    @Test
    fun `the rate limit of another request is no answer to the join`() = rigTest { rig ->
        rig.server.silent = true
        rig.socket.ready()
        rig.repository.startJoin(rig.channel)
        runCurrent()
        rig.events.tryEmit(error("RATE_LIMITED", "Rate limited: voice_stats"))
        rig.events.tryEmit(error("JOIN_REFUSED"))
        runCurrent()
        assertEquals(VoiceEndNotice.JoinRefused(rig.channel, VoiceJoinRefusal.CannotJoin), rig.repository.endNotice.value)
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
        assertOverForGood(rig, joins = 1)
        listening.cancel()
    }

    @Test
    fun `refused before the join was set up, the caller of the join hears the reason`() = rigTest { rig ->
        rig.socket.ready()
        rig.at("join:sent") { rig.repository.handleServerEventNow(rig.channel, error("CHANNEL_FULL")) }
        val joining = async { runCatching { rig.repository.joinChannel(rig.channel) } }
        runCurrent()

        val failure = joining.await().exceptionOrNull()
        assertEquals(VoiceJoinRefusal.ChannelFull, (failure as VoiceJoinRefusedException).refusal)
        assertFalse("no connection after the refusal: ${rig.log}", "pub" in rig.log)
        assertOverForGood(rig, joins = 1)
    }
}
