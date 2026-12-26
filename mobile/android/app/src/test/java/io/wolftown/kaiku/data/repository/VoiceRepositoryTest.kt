package io.wolftown.kaiku.data.repository

import android.content.Context
import app.cash.turbine.test
import io.mockk.coEvery
import io.mockk.coVerify
import io.mockk.every
import io.mockk.mockk
import io.mockk.mockkObject
import io.mockk.slot
import io.mockk.unmockkObject
import io.mockk.verify
import io.wolftown.kaiku.R
import io.wolftown.kaiku.data.voice.AudioRouteManager
import io.wolftown.kaiku.data.voice.IceTrouble
import io.wolftown.kaiku.data.voice.MicPermissionChecker
import io.wolftown.kaiku.data.voice.MissingMicPermissionException
import io.wolftown.kaiku.data.voice.PublisherLink
import io.wolftown.kaiku.data.voice.SessionGuard
import io.wolftown.kaiku.data.voice.VoiceEndNotice
import io.wolftown.kaiku.data.voice.VoiceLinkState
import io.wolftown.kaiku.data.voice.VoiceServiceEvent
import io.wolftown.kaiku.data.voice.VoiceServiceEvents
import io.wolftown.kaiku.data.voice.WebRtcManager
import io.wolftown.kaiku.data.ws.ClientEvent
import io.wolftown.kaiku.data.ws.KaikuWebSocket
import io.wolftown.kaiku.data.ws.VoiceRemovedReason
import io.wolftown.kaiku.data.ws.ServerEvent
import io.wolftown.kaiku.service.VoiceCallService
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.asCoroutineDispatcher
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import kotlinx.coroutines.flow.first

/**
 * Unit tests for [VoiceRepository]'s dual-PC signaling wiring.
 *
 * Verifies:
 * - Publisher offer / ICE candidate callbacks produce correct WS sends with
 *   `pcType` labels.
 * - Incoming `VoicePublisherAnswer` / `VoiceSubscriberOffer` / `VoiceIceCandidate`
 *   events route to the matching `WebRtcManager` method.
 * - The repository's `_isConnected` state follows `WebRtcManager.publisherLink`
 *   (the publisher connection alone).
 * - Rejoin after a lost connection (C32), forced leave (C31), the call service
 *   and the lock rule towards WebRTC.
 *
 * Out of scope:
 * - Error propagation (`onError` → `_error`); covered by Phase 2 workstream B.2.
 * - Screen share / participant state.
 * - Cleanup race conditions on `iceConnectedJob.cancel()`.
 */
@OptIn(ExperimentalCoroutinesApi::class)
class VoiceRepositoryTest {

    private lateinit var webRtcManager: WebRtcManager
    private lateinit var webSocket: KaikuWebSocket
    private lateinit var audioRouteManager: AudioRouteManager
    private lateinit var voiceServiceEvents: VoiceServiceEvents
    private lateinit var micPermissionChecker: MicPermissionChecker
    private lateinit var context: Context
    private lateinit var repository: VoiceRepository

    // Main is set to this dispatcher, so runTest shares its scheduler and
    // advanceUntilIdle() drives every coroutine the repository launches.
    private val testDispatcher = StandardTestDispatcher()
    private lateinit var voiceScope: CoroutineScope

    // Mutable backing flows for the WebSocket event stream and the publisher-
    // / subscriber-side ICE-connected StateFlow. Tests drive these to simulate
    // server events and dual-PC state transitions.
    private val wsEvents = MutableSharedFlow<ServerEvent>(extraBufferCapacity = 8)
    private val publisherLink = MutableStateFlow(PublisherLink(generation = 0L, connected = false))

    /** Generation of the fake WebRtcManager's connections; closePeerConnections bumps it. */
    private var rtcGen = 0L

    /** Inbound frames per socket (proof of carried). */
    private val inbound = MutableStateFlow(KaikuWebSocket.Inbound(1L, 0L))

    /** The id of the authenticated socket (null: none). Ids never repeat. */
    private val authSocket = MutableStateFlow<Long?>(1L)
    private var sockets = 1L

    /** The authenticated socket is lost. */
    private fun socketDown() {
        authSocket.value = null
    }

    /** A new socket is authenticated (its Ready arrived). */
    private fun socketUp() {
        authSocket.value = ++sockets
    }

    /** Whether a first join's publisher connects by itself after its offer (off: it never does). */
    private var firstJoinConnects = true

    /** A first join's new publisher connects, unless the test turned that off. */
    private fun connectFirstJoin() {
        if (firstJoinConnects && repository.linkState.value == VoiceLinkState.Connecting) setPublisher(true)
    }

    /** The publisher of the current connections reports (dis)connected. */
    private fun setPublisher(connected: Boolean) {
        publisherLink.value = PublisherLink(rtcGen, connected)
    }

    // Callback slots that capture what VoiceRepository wires into WebRtcManager.
    private val onPublisherOfferSlot = slot<(String) -> Unit>()
    private val onPublisherIceSlot = slot<(String) -> Unit>()
    private val onSubscriberAnswerSlot = slot<(String) -> Unit>()
    private val onSubscriberIceSlot = slot<(String) -> Unit>()

    private var iceTrouble: ((IceTrouble, Long) -> Unit)? = null

    @Before
    fun setUp() {
        Dispatchers.setMain(testDispatcher)
        voiceScope = CoroutineScope(SupervisorJob() + testDispatcher)
        webRtcManager = mockk(relaxed = true)
        webSocket = mockk(relaxed = true)
        audioRouteManager = mockk(relaxed = true)
        voiceServiceEvents = mockk(relaxed = true)
        micPermissionChecker = mockk()
        every { micPermissionChecker.isGranted() } returns true
        context = mockk(relaxed = true)

        // VoiceRepository.joinChannel calls VoiceCallService.start(...), which constructs
        // an Android Intent and would throw "Method putExtra in android.content.Intent not
        // mocked" under the default JVM test target. Stub the companion to a no-op.
        mockkObject(VoiceCallService.Companion)
        every { VoiceCallService.start(any(), any(), any(), any()) } answers {}
        every { VoiceCallService.stop(any()) } answers {}

        every { webSocket.events } returns wsEvents
        every { webSocket.send(any()) } returns true
        every { webRtcManager.onIceTrouble = any() } answers { iceTrouble = firstArg() }
        every { webRtcManager.publisherLink } returns publisherLink
        every { webRtcManager.currentGeneration } answers { rtcGen }
        every { webRtcManager.closePeerConnections() } answers {
            rtcGen++
            publisherLink.value = PublisherLink(rtcGen, false)
            rtcGen
        }
        // Peer connections are installed unless the session ended (the guard says no).
        coEvery { webRtcManager.createSubscriberPeerConnection(any()) } answers { firstArg<SessionGuard>().runIfCurrent {} }
        // The publisher of a first join connects once its offer is made (the
        // first join waits for it); a rejoin attempt's publisher connects only
        // when a test says so (setPublisher).
        coEvery { webRtcManager.createPublisherOffer(any()) } answers {
            val installed = firstArg<SessionGuard>().runIfCurrent {}
            if (installed) connectFirstJoin()
            installed
        }
        // Voice frames go out only on the socket they name, and only while it is
        // the authenticated one (like KaikuWebSocket.sendOn); they are recorded
        // through the same mock send.
        every { webSocket.authenticatedSocket } returns authSocket
        every { webSocket.inbound } returns inbound
        every { webSocket.sendOn(any(), any()) } answers {
            authSocket.value == firstArg<Long>() && webSocket.send(secondArg())
        }
        every { voiceServiceEvents.events } returns MutableSharedFlow()

        // Capture the callbacks so tests can invoke them directly.
        every { webRtcManager.onPublisherOffer = capture(onPublisherOfferSlot) } answers {}
        every { webRtcManager.onPublisherIceCandidate = capture(onPublisherIceSlot) } answers {}
        every { webRtcManager.onSubscriberAnswer = capture(onSubscriberAnswerSlot) } answers {}
        every { webRtcManager.onSubscriberIceCandidate = capture(onSubscriberIceSlot) } answers {}

        repository = VoiceRepository(
            webRtcManager = webRtcManager,
            webSocket = webSocket,
            audioRouteManager = audioRouteManager,
            voiceServiceEvents = voiceServiceEvents,
            micPermissionChecker = micPermissionChecker,
            context = context,
            voiceScope = voiceScope,
        )
    }

    @After
    fun tearDown() {
        voiceScope.cancel()
        unmockkObject(VoiceCallService.Companion)
        Dispatchers.resetMain()
    }

    @Test
    fun `join without mic permission fails fast`() = runTest {
        every { micPermissionChecker.isGranted() } returns false

        try {
            repository.joinChannel("ch-1")
            org.junit.Assert.fail("expected MissingMicPermissionException")
        } catch (_: MissingMicPermissionException) {
            // expected
        }

        coVerify(exactly = 0) { webRtcManager.initialize() }
        assertTrue(repository.currentChannelId.value == null)
    }

    @Test
    fun `service start failure leaves channel and sets error`() = runTest {
        val serviceEvents = MutableSharedFlow<VoiceServiceEvent>(extraBufferCapacity = 5)
        every { voiceServiceEvents.events } returns serviceEvents

        repository.joinChannel("ch-1")
        // The collector subscribes UNDISPATCHED inside joinChannel.
        assertEquals(1, serviceEvents.subscriptionCount.value)

        serviceEvents.emit(VoiceServiceEvent.StartFailed)
        advanceUntilIdle()

        assertEquals(R.string.voice_start_failed, repository.error.value)
        assertTrue(repository.currentChannelId.value == null)
        verify { webSocket.send(ClientEvent.VoiceLeave("ch-1")) }
    }

    @Test
    fun `joinChannel sends VoicePublisherOffer when onPublisherOffer fires`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        // Invoke the captured publisher-offer callback as if WebRtcManager produced an SDP.
        onPublisherOfferSlot.captured.invoke("v=0\r\no=- 1 IN IP4 0.0.0.0\r\n")

        verify { webSocket.send(match<ClientEvent.VoicePublisherOffer> { event ->
            event.channelId == "ch-1" && event.sdp.startsWith("v=0")
        }) }
    }

    @Test
    fun `joinChannel sends VoiceIceCandidate with pcType=publisher for publisher ICE`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        onPublisherIceSlot.captured.invoke("""{"candidate":"c0","sdpMLineIndex":0,"sdpMid":"0"}""")

        verify { webSocket.send(match<ClientEvent.VoiceIceCandidate> { event ->
            event.channelId == "ch-1" && event.pcType == "publisher" && event.candidate.contains("c0")
        }) }
    }

    @Test
    fun `joinChannel sends VoiceIceCandidate with pcType=subscriber for subscriber ICE`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        onSubscriberIceSlot.captured.invoke("""{"candidate":"c1","sdpMLineIndex":0,"sdpMid":"0"}""")

        verify { webSocket.send(match<ClientEvent.VoiceIceCandidate> { event ->
            event.channelId == "ch-1" && event.pcType == "subscriber" && event.candidate.contains("c1")
        }) }
    }

    @Test
    fun `VoicePublisherAnswer event routes to WebRtcManager handlePublisherAnswer`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        // The session's collector, next to the repository's own for the answers to joins.
        assertEquals(2, wsEvents.subscriptionCount.value)
        wsEvents.emit(ServerEvent.VoicePublisherAnswer(channelId = "ch-1", sdp = "v=0\r\no=answer\r\n"))
        advanceUntilIdle()

        // For the connections this session installed.
        coVerify { webRtcManager.handlePublisherAnswer(match { it.startsWith("v=0") }, rtcGen) }
    }

    @Test
    fun `VoiceSubscriberOffer event routes to WebRtcManager handleSubscriberOffer`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        // The session's collector, next to the repository's own for the answers to joins.
        assertEquals(2, wsEvents.subscriptionCount.value)
        wsEvents.emit(ServerEvent.VoiceSubscriberOffer(channelId = "ch-1", sdp = "v=0\r\no=offer\r\n"))
        advanceUntilIdle()

        coVerify { webRtcManager.handleSubscriberOffer(match { it.startsWith("v=0") }, rtcGen) }
    }

    @Test
    fun `_isConnected follows WebRtcManager publisherLink StateFlow`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        repository.isConnected.test {
            // The first join waits for its publisher: it is connected once the join is up.
            assertTrue(awaitItem())

            setPublisher(false)
            advanceUntilIdle()
            assertFalse(awaitItem())

            setPublisher(true)
            advanceUntilIdle()
            assertTrue(awaitItem())

            cancelAndIgnoreRemainingEvents()
        }
    }

    // -- Join owned by the repository (Task 19) -------------------------------

    @Test
    fun `startJoin without mic permission sets the string error`() = runTest {
        every { micPermissionChecker.isGranted() } returns false

        repository.startJoin("ch-1")
        advanceUntilIdle()

        assertEquals(R.string.voice_mic_permission_required, repository.error.value)
        assertEquals(null, repository.currentChannelId.value)
    }

    @Test
    fun `leave during join cancels the join and cleans up`() = runTest {
        coEvery { webRtcManager.createSubscriberPeerConnection(any()) } coAnswers { awaitCancellation() }

        repository.startJoin("ch-1")
        // Not advanceUntilIdle: a join that has not sent its voice_join after 60 s is given up.
        runCurrent()
        assertEquals("ch-1", repository.currentChannelId.value)

        repository.leaveChannel()
        advanceUntilIdle()

        assertEquals(null, repository.currentChannelId.value)
        // The join never sent voice_join, so there is nothing to leave.
        verify(exactly = 0) { webSocket.send(ClientEvent.VoiceLeave("ch-1")) }
        verify(exactly = 0) { webSocket.send(ClientEvent.VoiceJoin("ch-1")) }
        verify(atLeast = 1) { webRtcManager.closePeerConnections() }
        verify(atLeast = 1) { VoiceCallService.stop(any()) }
    }

    @Test
    fun `leave clears the channel before VoiceLeave is sent`() = runTest {
        repository.joinChannel("ch-1")
        var channelAtSend: String? = "unset"
        every { webSocket.send(ClientEvent.VoiceLeave("ch-1")) } answers {
            channelAtSend = repository.currentChannelId.value
            true
        }

        repository.leaveChannel()

        assertEquals(null, channelAtSend)
    }

    // -- Rejoin after a lost connection (C32) ---------------------------------

    /** The socket is lost and another one is authenticated. */
    private fun kotlinx.coroutines.test.TestScope.reconnect() {
        socketDown()
        runCurrent()
        socketUp()
        runCurrent()
    }

    private fun verifyJoins(count: Int) =
        verify(exactly = count) { webSocket.send(ClientEvent.VoiceJoin("ch-1")) }

    @Test
    fun `socket loss shows reconnecting without tearing anything down`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        socketDown()
        runCurrent()

        assertEquals(VoiceLinkState.Interrupted, repository.linkState.value)
        assertEquals("ch-1", repository.currentChannelId.value)
        verify(exactly = 0) { VoiceCallService.stop(any()) }
        verify(exactly = 0) { webRtcManager.closePeerConnections() }
    }

    @Test
    fun `another socket after a lost one rejoins after 1 s with fresh peer connections`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        verifyJoins(1)

        reconnect()
        assertEquals(VoiceLinkState.Rejoining(1), repository.linkState.value)
        advanceTimeBy(999); runCurrent()
        verifyJoins(1)
        advanceTimeBy(1); runCurrent()

        verifyJoins(2)
        verify(exactly = 1) { webRtcManager.closePeerConnections() }
        coVerify(exactly = 2) { webRtcManager.createSubscriberPeerConnection(any()) }
        coVerify(exactly = 2) { webRtcManager.createPublisherOffer(any()) }

        // Both peer connections connect: back to stable, service untouched.
        setPublisher(true)
        runCurrent()
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
        assertEquals("ch-1", repository.currentChannelId.value)
        verify(exactly = 0) { VoiceCallService.stop(any()) }
        verify(exactly = 1) { VoiceCallService.start(any(), any(), any(), any()) }
    }

    @Test
    fun `mute state is restored after a rejoin`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        repository.toggleMute()
        verify(exactly = 1) { webSocket.send(ClientEvent.VoiceMute("ch-1")) }

        reconnect()
        advanceTimeBy(1_000); runCurrent()

        verify(exactly = 2) { webSocket.send(ClientEvent.VoiceMute("ch-1")) }
        assertTrue(repository.isMuted.value)
    }

    @Test
    fun `not muted means no mute event after a rejoin`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        reconnect()
        advanceTimeBy(1_000); runCurrent()

        verify(exactly = 0) { webSocket.send(ClientEvent.VoiceMute("ch-1")) }
    }

    @Test
    fun `own leave cancels a pending rejoin`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        reconnect()
        advanceTimeBy(500); runCurrent()

        repository.leaveChannel()
        advanceTimeBy(60_000); runCurrent()

        verifyJoins(1)
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
        assertEquals(null, repository.endNotice.value)
    }

    @Test
    fun `a new socket without a voice session does nothing`() = runTest {
        advanceUntilIdle()
        reconnect()
        advanceTimeBy(60_000); runCurrent()

        verify(exactly = 0) { webSocket.send(ofType<ClientEvent.VoiceJoin>()) }
    }

    @Test
    fun `three failed attempts clear the voice state stop the service and offer rejoin`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        reconnect()

        // 1 s + 15 s timeout, 3 s + 15 s, 9 s + 15 s
        advanceTimeBy(58_000); runCurrent()

        verifyJoins(4)
        assertEquals(null, repository.currentChannelId.value)
        assertEquals(VoiceEndNotice.RejoinFailed("ch-1"), repository.endNotice.value)
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
        verify(atLeast = 1) { VoiceCallService.stop(any()) }
        verify { webSocket.send(ClientEvent.VoiceLeave("ch-1")) }

        // Nothing re-arms by itself.
        advanceTimeBy(60_000); runCurrent()
        verifyJoins(4)
    }

    @Test
    fun `rejoin action after giving up joins the channel again`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        reconnect()
        advanceTimeBy(58_000); runCurrent()

        repository.rejoin()
        advanceUntilIdle()

        assertEquals("ch-1", repository.currentChannelId.value)
        assertEquals(null, repository.endNotice.value)
    }

    @Test
    fun `a voice_error during an attempt fails it without a leave or a snackbar`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        reconnect()
        advanceTimeBy(1_000); runCurrent()
        verifyJoins(2)

        wsEvents.emit(ServerEvent.VoiceError(code = "VOICE_ERROR", message = "Already in voice channel"))
        runCurrent()

        // No special "already joined" handling: the attempt just failed.
        verify(exactly = 0) { webSocket.send(ClientEvent.VoiceLeave("ch-1")) }
        verifyJoins(2)
        assertEquals(null, repository.error.value)
        advanceTimeBy(3_000); runCurrent()
        verifyJoins(3)
    }

    @Test
    fun `ice disconnected only shows reconnecting`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        iceTrouble!!.invoke(IceTrouble.Disconnected, rtcGen)
        assertEquals(VoiceLinkState.Interrupted, repository.linkState.value)
        advanceTimeBy(60_000); runCurrent()

        verifyJoins(1)
        verify(exactly = 0) { webRtcManager.closePeerConnections() }

        // The publisher reports connected again.
        setPublisher(false); runCurrent()
        setPublisher(true)
        runCurrent()
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
    }

    @Test
    fun `ice failed on a live socket rejoins like a lost socket`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        iceTrouble!!.invoke(IceTrouble.Failed, rtcGen)
        advanceTimeBy(1_000); runCurrent()

        verifyJoins(2)
        verify(exactly = 1) { webRtcManager.closePeerConnections() }
    }

    // -- Forced leave (C31) ---------------------------------------------------

    @Test
    fun `voice_removed tears down clears state stops the service and says why`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        wsEvents.emit(ServerEvent.VoiceRemoved(channelId = "ch-1", reason = "banned"))
        advanceUntilIdle()

        assertEquals(null, repository.currentChannelId.value)
        assertEquals(
            VoiceEndNotice.Removed("ch-1", VoiceRemovedReason.Banned),
            repository.endNotice.value
        )
        assertFalse(repository.endNotice.value!!.canRejoin)
        verify(atLeast = 1) { webRtcManager.closePeerConnections() }
        verify(atLeast = 1) { VoiceCallService.stop(any()) }
        // The server already removed the peer: no voice_leave.
        verify(exactly = 0) { webSocket.send(ClientEvent.VoiceLeave("ch-1")) }
    }

    @Test
    fun `no rejoin after voice_removed even when the socket reconnects`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        wsEvents.emit(ServerEvent.VoiceRemoved(channelId = "ch-1", reason = "kicked"))
        advanceUntilIdle()
        reconnect()
        advanceTimeBy(60_000); runCurrent()

        verifyJoins(1)
        assertEquals(null, repository.currentChannelId.value)
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
    }

    @Test
    fun `voice_removed while a rejoin is pending cancels it`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        reconnect()
        advanceTimeBy(500); runCurrent()

        wsEvents.emit(ServerEvent.VoiceRemoved(channelId = "ch-1", reason = "permission_lost"))
        advanceTimeBy(60_000); runCurrent()

        verifyJoins(1)
        assertEquals(
            VoiceEndNotice.Removed("ch-1", VoiceRemovedReason.PermissionLost),
            repository.endNotice.value
        )
    }

    @Test
    fun `voice_removed with an unknown reason ends the call like kicked`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        wsEvents.emit(ServerEvent.VoiceRemoved(channelId = "ch-1", reason = "from_the_future"))
        advanceUntilIdle()

        assertEquals(
            VoiceEndNotice.Removed("ch-1", VoiceRemovedReason.Kicked),
            repository.endNotice.value
        )
    }

    @Test
    fun `voice_removed without a channel id applies to the current call`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        wsEvents.emit(ServerEvent.VoiceRemoved(channelId = null, reason = "channel_deleted"))
        advanceUntilIdle()

        assertEquals(null, repository.currentChannelId.value)
        assertEquals(
            VoiceEndNotice.Removed("ch-1", VoiceRemovedReason.ChannelDeleted),
            repository.endNotice.value
        )
    }

    @Test
    fun `voice_removed for another channel is ignored`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        wsEvents.emit(ServerEvent.VoiceRemoved(channelId = "ch-2", reason = "kicked"))
        advanceUntilIdle()

        assertEquals("ch-1", repository.currentChannelId.value)
        assertEquals(null, repository.endNotice.value)
    }

    @Test
    fun `every removal reason has its own line of text`() {
        val texts = VoiceRemovedReason.entries.map { VoiceEndNotice.Removed("c", it).message }
        assertEquals(VoiceRemovedReason.entries.size, texts.toSet().size)
    }

    @Test
    fun `a new join clears the removal notice`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        wsEvents.emit(ServerEvent.VoiceRemoved(channelId = "ch-1", reason = "kicked"))
        advanceUntilIdle()

        repository.joinChannel("ch-1")

        assertEquals(null, repository.endNotice.value)
    }

    // -- A session end always wins over a rejoin attempt ----------------------
    //
    // The log records what reached the WebRTC layer and the socket, in order.
    // A step hook runs a leave or a removal *inside* a rejoin step, the way a
    // second thread would interleave with the attempt in production.

    private val log: MutableList<String> = java.util.Collections.synchronizedList(mutableListOf())
    private val stepHooks = mutableMapOf<String, () -> Unit>()
    private val stepCounts = mutableMapOf<String, Int>()

    private fun step(name: String) {
        val n = (stepCounts[name] ?: 0) + 1
        stepCounts[name] = n
        stepHooks.remove("$name#$n")?.invoke()
    }

    private fun recordWebRtcAndSocket() {
        every { webRtcManager.closePeerConnections() } answers {
            step("close")
            log += "close"
            rtcGen++
            publisherLink.value = PublisherLink(rtcGen, false)
            rtcGen
        }
        // Like WebRtcManager: the native create runs (a leave or removal may
        // happen meanwhile), then the guard decides whether the PC is installed
        // or closed again.
        coEvery { webRtcManager.createSubscriberPeerConnection(any()) } coAnswers {
            step("createSub")
            val installed = firstArg<SessionGuard>().runIfCurrent {}
            log += if (installed) "createSub" else "createSub-discarded"
            installed
        }
        coEvery { webRtcManager.createPublisherOffer(any()) } coAnswers {
            step("createPub")
            val installed = firstArg<SessionGuard>().runIfCurrent {}
            log += if (installed) "createPub" else "createPub-discarded"
            if (installed) connectFirstJoin()
            installed
        }
        every { webSocket.send(any()) } answers {
            val name = firstArg<ClientEvent>()::class.simpleName!!
            log += "send:$name"
            step("send:$name")
            true
        }
    }

    private fun kotlinx.coroutines.test.TestScope.leaveNow() {
        log += "LEAVE"
        backgroundScope.launch(start = kotlinx.coroutines.CoroutineStart.UNDISPATCHED) {
            repository.leaveChannel()
        }
    }

    private fun removeNow() {
        log += "REMOVED"
        repository.handleServerEventNow("ch-1", ServerEvent.VoiceRemoved(channelId = "ch-1", reason = "kicked"))
    }

    /** Joins, loses the socket, and lets the first rejoin attempt start (it stops at [hook]). */
    private suspend fun kotlinx.coroutines.test.TestScope.runAttemptWith(
        hook: String,
        muted: Boolean = false,
        end: () -> Unit,
    ) {
        recordWebRtcAndSocket()
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        if (muted) repository.toggleMute()
        stepHooks[hook] = end
        reconnect()
        advanceTimeBy(1_000); runCurrent()
        advanceUntilIdle()
    }

    private fun assertSessionEndWon(marker: String) {
        val at = log.indexOf(marker)
        assertTrue("marker $marker missing: $log", at >= 0)
        val after = log.drop(at + 1)
        assertFalse("voice_join after $marker: $log", "send:VoiceJoin" in after)
        assertFalse("voice_mute after $marker: $log", "send:VoiceMute" in after)
        assertFalse("subscriber PC installed after $marker: $log", "createSub" in after)
        assertFalse("publisher PC installed after $marker: $log", "createPub" in after)
        val lastCreate = maxOf(log.lastIndexOf("createSub"), log.lastIndexOf("createPub"))
        assertTrue("a created PC was never closed: $log", log.lastIndexOf("close") > lastCreate)
        assertEquals(null, repository.currentChannelId.value)
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
        verify(atLeast = 1) { VoiceCallService.stop(any()) }
    }

    @Test
    fun `leave before the rejoin creates its peer connections wins`() = runTest {
        runAttemptWith("close#1") { leaveNow() }
        assertSessionEndWon("LEAVE")
    }

    @Test
    fun `leave while the subscriber PC is being created wins`() = runTest {
        runAttemptWith("createSub#2") { leaveNow() }
        assertSessionEndWon("LEAVE")
    }

    @Test
    fun `leave right after the rejoin sent voice_join wins`() = runTest {
        runAttemptWith("send:VoiceJoin#2", muted = true) { leaveNow() }
        assertSessionEndWon("LEAVE")
    }

    @Test
    fun `leave waits for the attempt to finish before the teardown`() = runTest {
        // The attempt's voice_join is out on the new socket when the user leaves.
        runAttemptWith("createPub#2") { leaveNow() }
        // The attempt's last step comes before voice_leave and the teardown.
        val leaveAt = log.indexOf("send:VoiceLeave")
        val lastAttemptStep = log.indexOfLast { it.startsWith("createSub") || it.startsWith("createPub") }
        assertTrue("teardown ran before the attempt finished: $log", lastAttemptStep in 0 until leaveAt)
    }

    @Test
    fun `leave during a rejoin sends no voice_leave for a peer that went with its socket`() = runTest {
        // The old peer died with socket 1; the attempt has not joined on socket 2 yet.
        runAttemptWith("createSub#2") { leaveNow() }
        assertSessionEndWon("LEAVE")
        // After the leave: the discarded connection, the attempt's clean-up, the teardown.
        assertEquals(listOf("createSub-discarded", "close", "close"), log.drop(log.indexOf("LEAVE") + 1))
    }

    @Test
    fun `voice_removed before the rejoin creates its peer connections wins`() = runTest {
        runAttemptWith("close#1") { removeNow() }
        assertSessionEndWon("REMOVED")
    }

    @Test
    fun `voice_removed while the subscriber PC is being created wins`() = runTest {
        runAttemptWith("createSub#2") { removeNow() }
        assertSessionEndWon("REMOVED")
    }

    @Test
    fun `voice_removed right after the rejoin sent voice_join wins`() = runTest {
        runAttemptWith("send:VoiceJoin#2") { removeNow() }
        assertSessionEndWon("REMOVED")
    }

    // -- Attempt timeout, socket loss, the 60 s without a socket --------------

    @Test
    fun `an attempt times out after 15 s and its connections are closed at once`() = runTest {
        recordWebRtcAndSocket()
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        reconnect()
        advanceTimeBy(1_000); runCurrent()
        verifyJoins(2)
        val closesAtStart = log.count { it == "close" }

        advanceTimeBy(14_999); runCurrent()
        assertEquals(closesAtStart, log.count { it == "close" })
        advanceTimeBy(1); runCurrent()
        // Timed out at 16 s: closed now, not when attempt 2 starts at 19 s.
        assertEquals(closesAtStart + 1, log.count { it == "close" })
        verifyJoins(2)
        advanceTimeBy(3_000); runCurrent()
        verifyJoins(3)
    }

    @Test
    fun `socket loss during attempt 3 keeps the budget and the next socket recovers`() = runTest {
        recordWebRtcAndSocket()
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        reconnect()
        // Attempts 1 and 2 time out: 1 s + 15 s, 3 s + 15 s; attempt 3 starts at 43 s.
        advanceTimeBy(43_000); runCurrent()
        verifyJoins(4)
        assertEquals(VoiceLinkState.Rejoining(3), repository.linkState.value)
        val closes = log.count { it == "close" }

        advanceTimeBy(5_000); runCurrent()
        socketDown()
        runCurrent()
        // The attempt is cancelled and its connections discarded at once.
        assertEquals(closes + 1, log.count { it == "close" })

        // Its timeout (58 s) passes without a give-up.
        advanceTimeBy(20_000); runCurrent()
        assertEquals("ch-1", repository.currentChannelId.value)
        assertEquals(null, repository.endNotice.value)
        verify(exactly = 0) { VoiceCallService.stop(any()) }

        socketUp()
        advanceTimeBy(9_000); runCurrent()
        verifyJoins(5)
        connectPublisher()
        runCurrent()

        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
        assertEquals("ch-1", repository.currentChannelId.value)
        verify(exactly = 0) { VoiceCallService.stop(any()) }
    }

    @Test
    fun `60 s without an authenticated socket gives up like the third failure`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()

        socketDown()
        runCurrent()
        advanceTimeBy(59_999); runCurrent()
        assertEquals("ch-1", repository.currentChannelId.value)

        advanceTimeBy(1); runCurrent()
        assertEquals(null, repository.currentChannelId.value)
        assertEquals(VoiceEndNotice.RejoinFailed("ch-1", wasMuted = false), repository.endNotice.value)
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
        verify(atLeast = 1) { VoiceCallService.stop(any()) }
        verify(atLeast = 1) { webRtcManager.closePeerConnections() }

        // A socket that comes back later does not pull the user back in.
        socketUp()
        advanceTimeBy(60_000); runCurrent()
        verifyJoins(1)
    }

    // -- Success is the publisher connection alone ----------------------------

    @Test
    fun `a rejoin into an empty channel succeeds on the publisher alone`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        reconnect()
        advanceTimeBy(1_000); runCurrent()
        verifyJoins(2)

        // Nobody else publishes, so the server sends no subscriber offer.
        connectPublisher()
        runCurrent()

        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
        assertTrue(repository.isConnected.value)
        advanceTimeBy(120_000); runCurrent()
        verifyJoins(2)
        assertEquals("ch-1", repository.currentChannelId.value)
    }

    // -- The mute state agrees in both layers ---------------------------------

    private var rtcMuted = false

    /** The publisher PC reports connected; the subscriber stays new (empty room). */
    private fun connectPublisher() {
        setPublisher(true)
    }

    private fun trackRtcMute() {
        every { webRtcManager.setMuted(any()) } answers { rtcMuted = firstArg() }
        every { webRtcManager.isMuted } answers { rtcMuted }
    }

    @Test
    fun `give-up while muted resets both layers and Rejoin restores the mute`() = runTest {
        trackRtcMute()
        recordWebRtcAndSocket()
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        repository.toggleMute()
        assertTrue(rtcMuted && repository.isMuted.value)

        reconnect()
        advanceTimeBy(70_000); runCurrent()
        assertEquals(null, repository.currentChannelId.value)
        // Nothing is captured after the give-up; both layers say "not muted".
        assertEquals(repository.isMuted.value, rtcMuted)
        assertFalse(rtcMuted)

        log.clear()
        repository.rejoin()
        advanceUntilIdle()

        // The user's last choice is back in both layers, before the mic track exists.
        assertTrue(repository.isMuted.value)
        assertTrue(rtcMuted)
        val joinAt = log.indexOf("send:VoiceJoin")
        val muteAt = log.indexOf("send:VoiceMute")
        assertTrue("server not told about the mute: $log", joinAt in 0 until muteAt)
    }

    @Test
    fun `kick and leave while muted leave both layers unmuted`() = runTest {
        trackRtcMute()
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        repository.toggleMute()
        wsEvents.emit(ServerEvent.VoiceRemoved(channelId = "ch-1", reason = "kicked"))
        advanceUntilIdle()
        assertFalse(repository.isMuted.value)
        assertFalse(rtcMuted)

        repository.joinChannel("ch-1")
        advanceUntilIdle()
        repository.toggleMute()
        repository.leaveChannel()
        assertFalse(repository.isMuted.value)
        assertFalse(rtcMuted)
    }

    // -- Errors during a rejoin, logout, the first join -----------------------

    @Test
    fun `a WebRTC error during a rejoin attempt fails the attempt without a snackbar`() = runTest {
        var onError: ((String) -> Unit)? = null
        every { webRtcManager.onError = any() } answers { onError = firstArg() }
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        reconnect()
        advanceTimeBy(1_000); runCurrent()
        verifyJoins(2)

        onError!!.invoke("SDP setPublisherRemoteDesc failed")
        runCurrent()

        assertEquals(null, repository.error.value)
        // The attempt failed at once: attempt 2 follows 3 s later, not after the timeout.
        advanceTimeBy(3_000); runCurrent()
        verifyJoins(3)
    }

    @Test
    fun `logout clears the end notice`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        reconnect()
        advanceTimeBy(70_000); runCurrent()
        assertTrue(repository.endNotice.value is VoiceEndNotice.RejoinFailed)

        // SessionTeardown.onLogout calls leaveChannel().
        repository.leaveChannel()

        assertEquals(null, repository.endNotice.value)
    }

    @Test
    fun `a socket change during the first join waits for the join before rejoining`() = runTest {
        recordWebRtcAndSocket()
        val gate = kotlinx.coroutines.CompletableDeferred<Unit>()
        coEvery { webRtcManager.createPublisherOffer(any()) } coAnswers {
            gate.await()
            log += "createPub"
            true
        }
        repository.startJoin("ch-1")
        runCurrent()
        reconnect()
        advanceTimeBy(5_000); runCurrent()
        // The join is still creating its publisher: the attempt has not touched anything.
        assertFalse("close" in log)

        gate.complete(Unit)
        runCurrent()
        advanceTimeBy(1_000); runCurrent()
        val pubAt = log.indexOf("createPub")
        assertTrue("attempt closed the join's connections: $log", pubAt in 0 until log.indexOf("close"))
    }

    // -- Only the attempt's own connections count ------------------------------

    @Test
    fun `a success of an older publisher does not complete the current attempt`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        reconnect()
        advanceTimeBy(1_000); runCurrent()
        verifyJoins(2)
        val ownGeneration = rtcGen

        // A callback of the retired connection publishes CONNECTED late.
        publisherLink.value = PublisherLink(ownGeneration - 1, connected = true)
        runCurrent()
        assertEquals(VoiceLinkState.Rejoining(1), repository.linkState.value)

        // Only the attempt's own publisher completes it.
        publisherLink.value = PublisherLink(ownGeneration, connected = true)
        runCurrent()
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
        verifyJoins(2)
    }

    @Test
    fun `an ICE failure of an older connection does not fail the current attempt`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        reconnect()
        advanceTimeBy(1_000); runCurrent()
        verifyJoins(2)

        iceTrouble!!.invoke(IceTrouble.Failed, rtcGen - 1)
        advanceTimeBy(3_000); runCurrent()

        // Still attempt 1 (no early failure, so no attempt 2 after 3 s).
        verifyJoins(2)
        setPublisher(true)
        runCurrent()
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
    }

    @Test
    fun `the Ready event of the socket in use starts no rejoin`() = runTest {
        recordWebRtcAndSocket()
        repository.joinChannel("ch-1") // on authenticated socket 1
        advanceUntilIdle()

        // Not a socket loss: the socket's id did not change.
        wsEvents.emit(ServerEvent.Ready(userId = "me"))
        advanceTimeBy(60_000); runCurrent()

        verifyJoins(1)
        assertFalse("close" in log)
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
        assertEquals("ch-1", repository.currentChannelId.value)
    }

    // -- Voice signalling waits for an authenticated socket --------------------

    private fun verifyNoVoiceFrames() {
        verify(exactly = 0) { webSocket.send(ofType<ClientEvent.VoiceJoin>()) }
        verify(exactly = 0) { webSocket.send(ofType<ClientEvent.VoiceLeave>()) }
        verify(exactly = 0) { webSocket.send(ofType<ClientEvent.VoiceMute>()) }
        verify(exactly = 0) { webSocket.send(ofType<ClientEvent.VoiceUnmute>()) }
        verify(exactly = 0) { webSocket.send(ofType<ClientEvent.VoicePublisherOffer>()) }
        verify(exactly = 0) { webSocket.send(ofType<ClientEvent.VoiceIceCandidate>()) }
    }

    @Test
    fun `a join requested while the socket authenticates is held and sent once after Ready`() = runTest {
        // Authenticate is out, Ready not yet: a frame now would reach the server
        // with unknown timing, so nothing voice-related is sent.
        socketDown()
        repository.startJoin("ch-1")
        advanceTimeBy(5_000); runCurrent()
        verifyNoVoiceFrames()
        assertEquals("ch-1", repository.currentChannelId.value)
        assertFalse(repository.isConnected.value) // the UI shows "connecting"
        coVerify(exactly = 0) { webRtcManager.createPublisherOffer(any()) }

        // The socket's Ready: it is the authenticated socket now.
        socketUp()
        wsEvents.emit(ServerEvent.Ready(userId = "me"))
        runCurrent()
        verifyJoins(1)
        coVerify(exactly = 1) { webRtcManager.createPublisherOffer(any()) }

        // That starts no recovery: no second join, connections untouched.
        advanceTimeBy(60_000); runCurrent()
        verifyJoins(1)
        verify(exactly = 0) { webRtcManager.closePeerConnections() }
        setPublisher(true)
        runCurrent()
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
        assertTrue(repository.isConnected.value)
    }

    @Test
    fun `leaving while the join is held sends nothing`() = runTest {
        socketDown()
        repository.startJoin("ch-1")
        advanceTimeBy(5_000); runCurrent()

        repository.leaveChannel()
        socketUp()
        advanceTimeBy(60_000); runCurrent()

        verifyNoVoiceFrames()
        assertEquals(null, repository.currentChannelId.value)
        verify(atLeast = 1) { VoiceCallService.stop(any()) }
    }

    @Test
    fun `a mute toggled while the join is held goes out right after the join`() = runTest {
        recordWebRtcAndSocket()
        socketDown()
        repository.startJoin("ch-1")
        advanceTimeBy(1_000); runCurrent()
        repository.toggleMute()
        verifyNoVoiceFrames()

        socketUp()
        runCurrent()

        assertEquals(log.indexOf("send:VoiceJoin") + 1, log.indexOf("send:VoiceMute"))
        verify(exactly = 1) { webSocket.send(ClientEvent.VoiceMute("ch-1")) }
    }

    @Test
    fun `a full channel cannot destroy a call whose join was held for Ready`() = runTest {
        // The server would refuse any second voice_join of this user (full channel).
        var joins = 0
        every { webSocket.send(ofType<ClientEvent.VoiceJoin>()) } answers {
            if (++joins > 1) {
                wsEvents.tryEmit(ServerEvent.VoiceError(code = "VOICE_ERROR", message = "Channel is full"))
            }
            true
        }
        socketDown()
        repository.startJoin("ch-1")
        runCurrent()
        socketUp()
        wsEvents.emit(ServerEvent.Ready(userId = "me"))
        runCurrent()
        setPublisher(true)
        advanceTimeBy(120_000); runCurrent()

        assertEquals(1, joins)
        assertEquals("ch-1", repository.currentChannelId.value)
        assertTrue(repository.isConnected.value)
        assertEquals(null, repository.endNotice.value)
        verify(exactly = 0) { webRtcManager.closePeerConnections() }
    }

    @Test
    fun `switching channels during a join stuck in a native step ends up in the new channel`() = runTest {
        socketDown()
        val gate = kotlinx.coroutines.CompletableDeferred<Unit>()
        var firstInit = true
        coEvery { webRtcManager.initialize() } coAnswers {
            if (firstInit) {
                firstInit = false
                // A native step that does not stop for cancellation.
                kotlinx.coroutines.withContext(kotlinx.coroutines.NonCancellable) { gate.await() }
            }
        }
        repository.startJoin("ch-1")
        runCurrent()
        advanceTimeBy(30_000); runCurrent()

        // The user taps channel 2: channel 1's session ends, and its teardown
        // and the new join wait until the stuck step is over.
        repository.startJoin("ch-2")
        runCurrent()
        advanceTimeBy(60_000); runCurrent()
        assertEquals("ch-1", repository.currentChannelId.value)

        gate.complete(Unit)
        advanceTimeBy(1_000); runCurrent()

        // Channel 1 is torn down (its join never went out: nothing to leave)
        // and the tap on channel 2 was not lost.
        assertEquals("ch-2", repository.currentChannelId.value)
        verify(atLeast = 1) { VoiceCallService.stop(any()) }
        verify(exactly = 0) { webSocket.send(ClientEvent.VoiceLeave("ch-1")) }
        assertEquals(null, repository.endNotice.value)

        // Channel 2's join is held until a socket is authenticated.
        socketUp()
        runCurrent()
        verify(exactly = 1) { webSocket.send(ClientEvent.VoiceJoin("ch-2")) }
        verify(exactly = 0) { webSocket.send(ClientEvent.VoiceJoin("ch-1")) }
    }

    @Test
    fun `switching channels while the first join completes leaves the first channel`() = runTest {
        recordWebRtcAndSocket()
        var first = true
        coEvery { webRtcManager.createPublisherOffer(any()) } coAnswers {
            if (first) {
                first = false
                awaitCancellation()
            }
            firstArg<SessionGuard>().runIfCurrent {}.also { if (it) connectFirstJoin() }
        }
        // voice_join for channel 1 is out, its publisher is still being created.
        repository.startJoin("ch-1")
        runCurrent()
        verifyJoins(1)

        repository.startJoin("ch-2")
        advanceUntilIdle()

        // The server got channel 1's voice_join, so it gets its voice_leave before channel 2 is joined.
        assertEquals("ch-2", repository.currentChannelId.value)
        io.mockk.verifyOrder {
            webSocket.send(ClientEvent.VoiceJoin("ch-1"))
            webSocket.send(ClientEvent.VoiceLeave("ch-1"))
            webSocket.send(ClientEvent.VoiceJoin("ch-2"))
        }
        verify(exactly = 1) { webSocket.send(ClientEvent.VoiceJoin("ch-2")) }
    }

    @Test
    fun `a give-up does not cancel the user's join to another channel`() = runTest {
        repository.startJoin("ch-1")
        advanceUntilIdle()
        // The user taps channel 2 while the give-up of channel 1 tears down.
        var tapped = false
        every { VoiceCallService.stop(any()) } answers {
            if (!tapped) {
                tapped = true
                repository.startJoin("ch-2")
            }
        }

        socketDown()
        runCurrent()
        advanceTimeBy(60_000); runCurrent()
        assertTrue(tapped)
        socketUp()
        runCurrent()

        assertEquals("ch-2", repository.currentChannelId.value)
        verify(exactly = 1) { webSocket.send(ClientEvent.VoiceJoin("ch-2")) }
        verify(exactly = 1) { webSocket.send(ClientEvent.VoiceJoin("ch-1")) }
    }

    @Test
    fun `a first join whose publisher never connects ends after 15 s with couldn't connect`() = runTest {
        firstJoinConnects = false
        repository.startJoin("ch-1")
        runCurrent()
        verifyJoins(1)
        assertEquals(VoiceLinkState.Connecting, repository.linkState.value)

        advanceTimeBy(14_999); runCurrent()
        assertEquals("ch-1", repository.currentChannelId.value)
        advanceTimeBy(1); runCurrent()

        // Over: no rejoin attempt, voice_leave for the peer it created, service stopped.
        verifyJoins(1)
        assertEquals(null, repository.currentChannelId.value)
        assertEquals(VoiceEndNotice.RejoinFailed("ch-1", neverConnected = true), repository.endNotice.value)
        verify { webSocket.send(ClientEvent.VoiceLeave("ch-1")) }
        verify(atLeast = 1) { VoiceCallService.stop(any()) }
    }

    /** The signed-in session ends: the voice part of the hook, as the token store runs it. */
    private fun signOut() {
        // The owner runs on this test's thread and cannot finish while the hook waits for it.
        repository.releaseWaitMs = 20
        repository.endForSignOut()
    }

    /** Lets the cancelled owner finish, then waits for the release on its own thread. */
    private fun kotlinx.coroutines.test.TestScope.releaseAfterSignOut() {
        advanceUntilIdle()
        assertTrue(repository.lastRelease!!.await(5, java.util.concurrent.TimeUnit.SECONDS))
        advanceUntilIdle()
    }

    @Test
    fun `sign-out ends the call at once and nothing of it goes out afterwards`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        verifyJoins(1)

        signOut()

        // Synchronously, before the account state is cleared: the session is over and the peer told.
        assertEquals(null, repository.currentChannelId.value)
        verify(exactly = 1) { webSocket.send(ClientEvent.VoiceLeave("ch-1")) }
        // Behind the owner (which runs on this test's thread): microphone and service released.
        releaseAfterSignOut()
        verify(atLeast = 1) { webRtcManager.closePeerConnections() }
        verify(atLeast = 1) { VoiceCallService.stop(any()) }
        verify(atLeast = 1) { audioRouteManager.abandonAudioFocus() }

        // No rejoin and no notice, whatever the socket does; the later teardown sends no second leave.
        reconnect()
        advanceTimeBy(120_000); runCurrent()
        repository.leaveChannel()
        advanceUntilIdle()
        verifyJoins(1)
        verify(exactly = 1) { webSocket.send(ClientEvent.VoiceLeave("ch-1")) }
        assertEquals(null, repository.endNotice.value)
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
    }

    // -- Proof of carried ------------------------------------------------------

    private var deadSocketReports = 0

    private fun repositoryWithClock(clock: () -> Long) = VoiceRepository(
        webRtcManager = webRtcManager,
        webSocket = webSocket,
        audioRouteManager = audioRouteManager,
        voiceServiceEvents = voiceServiceEvents,
        micPermissionChecker = micPermissionChecker,
        context = context,
        voiceScope = voiceScope,
        elapsedClock = { clock() },
        deadSocket = { deadSocketReports++ },
    )

    @Test
    fun `after a gap a ping answered on the carrying socket keeps the call up`() = runTest {
        var real = 0L
        repository = repositoryWithClock { real }
        every { webRtcManager.publisherConnectedNow() } returns true
        every { webSocket.send(ClientEvent.Ping) } answers {
            inbound.value = KaikuWebSocket.Inbound(1L, inbound.value.frames + 1)
            true
        }
        repository.joinChannel("ch-1")
        runCurrent()

        real += 30_000
        advanceTimeBy(5_000); runCurrent()

        verify(exactly = 1) { webSocket.send(ClientEvent.Ping) }
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
        assertEquals("ch-1", repository.currentChannelId.value)
        repository.leaveChannel()
    }

    @Test
    fun `after a gap without a fresh frame the call is not carried and recovers on the next socket`() = runTest {
        var real = 0L
        repository = repositoryWithClock { real }
        every { webRtcManager.publisherConnectedNow() } returns true
        repository.joinChannel("ch-1")
        runCurrent()

        real += 30_000
        advanceTimeBy(5_000); runCurrent()
        advanceTimeBy(5_000); runCurrent() // the ping is not answered within 5 s

        assertEquals(VoiceLinkState.Interrupted, repository.linkState.value)
        verifyJoins(1)
        // The connection is told at once instead of waiting for its watchdog.
        assertEquals(1, deadSocketReports)
        // The connection manager replaces the dead socket: the call rejoins on it.
        socketUp()
        runCurrent()
        advanceTimeBy(1_000); runCurrent()
        verifyJoins(2)
        repository.leaveChannel()
    }

    @Test
    fun `after a gap a dead socket is found and reported even when the publisher is down too`() = runTest {
        var real = 0L
        repository = repositoryWithClock { real }
        every { webRtcManager.publisherConnectedNow() } returns false // the media died as well
        repository.joinChannel("ch-1")
        runCurrent()

        real += 30_000
        advanceTimeBy(5_000); runCurrent()
        advanceTimeBy(5_000); runCurrent() // the ping is not answered within 5 s

        // The socket was asked whatever the media says, found dead and reported at once.
        verify(exactly = 1) { webSocket.send(ClientEvent.Ping) }
        assertEquals(1, deadSocketReports)
        // No rejoin attempt is spent on the dead socket.
        advanceTimeBy(2_000); runCurrent()
        verifyJoins(1)
        assertEquals(VoiceLinkState.Interrupted, repository.linkState.value)
        repository.leaveChannel()
    }

    @Test
    fun `a rejoin whose set-up outlasts the 60 s sends no voice_join`() = runTest {
        var real = 0L
        val rig = VoiceRig(this, clock = { real })
        try {
            rig.joinAndConnect()
            rig.socket.drop()
            runCurrent()
            rig.socket.ready()
            runCurrent()
            // The attempt fetches its ICE configuration; the phone sleeps through it and the
            // answer comes with the wake-up.
            rig.at("sub:create", nth = 2) { real += 70_000 }
            advanceTimeBy(1_000); runCurrent()

            assertEquals("a voice_join went out after more than 60 s without one: ${rig.log}", listOf(1L), rig.joins())
            rig.assertGaveUp()
        } finally {
            rig.close()
        }
    }

    @Test
    fun `a first join that waited longer than 60 s by the instant of its send sends no voice_join`() = runTest {
        var real = 0L
        val rig = VoiceRig(this, clock = { real })
        try {
            // The first join waits for a socket.
            rig.repository.startJoin(rig.channel)
            runCurrent()
            assertTrue(rig.joins().isEmpty())
            // The socket comes after 59 s. Everything before the send still sees time left; the
            // phone sleeps through the last instant before the frame goes out.
            real += 59_000
            rig.at("socket:ready") {
                var armed = true
                rig.sessions.onRead = {
                    if (armed) {
                        armed = false
                        real += 2_000
                    }
                }
            }
            rig.socket.ready()
            runCurrent()

            assertEquals("a first voice_join went out after more than 60 s without one: ${rig.log}", emptyList<Long>(), rig.joins())
        } finally {
            rig.sessions.onRead = {}
            rig.close()
        }
    }

    @Test
    fun `a call join cancelled while it leaves the previous channel opens nothing`() = runTest {
        recordWebRtcAndSocket()
        repository.joinChannel("ch-1") // a guild voice channel
        advanceUntilIdle()
        lateinit var callJoin: kotlinx.coroutines.Job
        // The hang-up comes while the join is still leaving ch-1.
        stepHooks["close#1"] = { callJoin.cancel() }
        callJoin = backgroundScope.launch {
            repository.joinCall("dm-1", "Anna") { io.wolftown.kaiku.data.voice.RejoinVerdict.Allowed }
        }
        advanceUntilIdle()
        runCurrent()

        verify(exactly = 0) { webSocket.send(ClientEvent.VoiceJoin("dm-1")) }
        assertEquals(null, repository.currentChannelId.value)
        assertTrue(callJoin.isCancelled)
    }

    @Test
    fun `sign-out leaves nothing of the session behind even if no teardown follows`() = runTest {
        val serviceEvents = MutableSharedFlow<VoiceServiceEvent>(extraBufferCapacity = 5)
        every { voiceServiceEvents.events } returns serviceEvents
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        assertEquals(1, serviceEvents.subscriptionCount.value)

        signOut()
        releaseAfterSignOut()

        // No collector of the old session stays (a later Mute would fire twice), its callbacks are gone.
        assertEquals(0, serviceEvents.subscriptionCount.value)
        verify { webRtcManager.onPublisherOffer = null }
        assertEquals(false, repository.isConnected.value)
    }

    /**
     * A teardown of the media as the test saw it: on which thread, and which locks were held.
     * [threadName] is the thread's own name, read at the call: with coroutine debugging on (as
     * in unit tests) a thread's name carries the running coroutine (" @coroutine#n") until that
     * coroutine ends, so a name read later depends on timing.
     */
    private class Release(val thread: Thread, val threadName: String, val callerLockHeld: Boolean, val doorHeld: Boolean, val stack: String)

    /** A repository whose owner runs on a thread of its own, as in the app; joined to ch-1 and up. */
    private fun withOwnerThread(body: (releases: MutableList<Release>, storageLock: Any) -> Unit) {
        val ownerThread = java.util.concurrent.Executors.newSingleThreadExecutor()
        val realScope = CoroutineScope(SupervisorJob() + ownerThread.asCoroutineDispatcher())
        try {
            repository = VoiceRepository(
                webRtcManager = webRtcManager,
                webSocket = webSocket,
                audioRouteManager = audioRouteManager,
                voiceServiceEvents = voiceServiceEvents,
                micPermissionChecker = micPermissionChecker,
                context = context,
                voiceScope = realScope,
            )
            kotlinx.coroutines.runBlocking {
                kotlinx.coroutines.withTimeout(5_000) {
                    repository.joinChannel("ch-1")
                    // The owner has finished the first join and waits, up: nothing of it is still running.
                    repository.linkState.first { it == VoiceLinkState.Stable }
                }
            }
            val storageLock = Any()
            val releases = java.util.Collections.synchronizedList(mutableListOf<Release>())
            every { webRtcManager.closePeerConnections() } answers {
                releases += Release(
                    Thread.currentThread(),
                    Thread.currentThread().name.substringBefore(" @"),
                    Thread.holdsLock(storageLock),
                    repository.doorHeldForTest,
                    Thread.currentThread().stackTrace.drop(2).take(25).joinToString("\n") { "    $it" },
                )
                rtcGen++
                rtcGen
            }
            body(releases, storageLock)
        } finally {
            realScope.cancel()
            ownerThread.shutdown()
        }
    }

    private fun List<Release>.describe() = joinToString("\n----\n") { "${it.threadName}\n${it.stack}" }

    @Test
    fun `sign-out releases the media on another thread, never under the caller's locks, before it returns`() =
        withOwnerThread { releases, storageLock ->
            // The session runs when the sign-out comes: the sign-out is the one that ends it.
            assertEquals("ch-1", repository.currentChannelId.value)
            val caller = Thread.currentThread()

            synchronized(storageLock) { repository.endForSignOut() }

            // Exactly once, behind the owner, under the door, on the release thread.
            assertEquals("the media was not torn down exactly once:\n${releases.describe()}", 1, releases.size)
            val release = releases.single()
            assertTrue("released on the caller's thread", release.thread !== caller)
            assertEquals("released by another thread than the sign-out's release:\n${releases.describe()}", "voice-release", release.threadName)
            assertEquals("released under the caller's lock", false, release.callerLockHeld)
            assertTrue("released outside the door", release.doorHeld)
        }

    @Test
    fun `a session that ended by itself before the sign-out is torn down once, under the door, and the sign-out adds nothing`() =
        withOwnerThread { releases, storageLock ->
            // Removed by the server: the session ends and is torn down by the session's side.
            kotlinx.coroutines.runBlocking {
                wsEvents.emit(ServerEvent.VoiceRemoved(channelId = "ch-1", reason = "kicked"))
                kotlinx.coroutines.withTimeout(5_000) { repository.currentChannelId.first { it == null } }
            }
            val ended = java.util.concurrent.TimeUnit.SECONDS.toNanos(5) + System.nanoTime()
            while (releases.isEmpty() && System.nanoTime() < ended) Thread.yield()
            val caller = Thread.currentThread()

            synchronized(storageLock) { repository.endForSignOut() }

            assertEquals("the media was not torn down exactly once:\n${releases.describe()}", 1, releases.size)
            val release = releases.single()
            assertTrue("released on the caller's thread", release.thread !== caller)
            assertEquals(false, release.callerLockHeld)
            assertTrue("released outside the door", release.doorHeld)
        }

    @Test
    fun `a DM call asks for the earpiece, a voice channel for the speaker`() = runTest {
        repository.joinCall("ch-1", "Anna") { io.wolftown.kaiku.data.voice.RejoinVerdict.Allowed }
        advanceUntilIdle()
        verify { audioRouteManager.requestAudioFocus(true) }
        repository.leaveChannel()
        repository.joinChannel("ch-2")
        advanceUntilIdle()
        verify { audioRouteManager.requestAudioFocus(false) }
    }

    @Test
    fun `after a gap a socket that answers while the publisher is down is not reported dead`() = runTest {
        var real = 0L
        repository = repositoryWithClock { real }
        every { webRtcManager.publisherConnectedNow() } returns false
        every { webSocket.send(ClientEvent.Ping) } answers {
            inbound.value = KaikuWebSocket.Inbound(1L, inbound.value.frames + 1)
            true
        }
        repository.joinChannel("ch-1")
        runCurrent()

        real += 30_000
        advanceTimeBy(5_000); runCurrent()
        advanceTimeBy(1_000); runCurrent()

        assertEquals(0, deadSocketReports)
        verifyJoins(2) // rejoined on the same, healthy socket
        repository.leaveChannel()
    }

    // -- DM call sessions ---------------------------------------

    private fun kotlinx.coroutines.test.TestScope.collectCallEnds(): MutableList<io.wolftown.kaiku.data.call.CallVoiceEnd> {
        val ends = mutableListOf<io.wolftown.kaiku.data.call.CallVoiceEnd>()
        backgroundScope.launch(start = kotlinx.coroutines.CoroutineStart.UNDISPATCHED) {
            repository.callEnds.collect { ends += it }
        }
        return ends
    }

    @Test
    fun `a call session asks the gate before a rejoin and a refusal ends it without Rejoin`() = runTest {
        val ends = collectCallEnds()
        var asked = 0
        repository.joinCall("ch-1", "Anna") { asked++; io.wolftown.kaiku.data.voice.RejoinVerdict.Refused }
        advanceUntilIdle()
        verifyJoins(1)

        reconnect()
        advanceTimeBy(1_000); runCurrent()
        advanceUntilIdle()

        assertEquals(1, asked)
        // No voice_join on the new socket: the call is over on the server.
        verifyJoins(1)
        assertEquals(null, repository.currentChannelId.value)
        assertEquals(null, repository.endNotice.value)
        assertEquals(
            listOf(io.wolftown.kaiku.data.call.CallVoiceEnd(0L, io.wolftown.kaiku.data.call.VoiceEnd.Refused)),
            ends,
        )
    }

    @Test
    fun `a call session rejoins when the gate allows it`() = runTest {
        repository.joinCall("ch-1", "Anna") { io.wolftown.kaiku.data.voice.RejoinVerdict.Allowed }
        advanceUntilIdle()
        reconnect()
        advanceTimeBy(1_000); runCurrent()
        verifyJoins(2)
    }

    @Test
    fun `a gate that cannot ask uses up an attempt and asks again`() = runTest {
        var asked = 0
        repository.joinCall("ch-1", "Anna") { asked++; io.wolftown.kaiku.data.voice.RejoinVerdict.Unknown }
        advanceUntilIdle()
        reconnect()
        advanceTimeBy(1_000); runCurrent()
        advanceTimeBy(3_000); runCurrent()
        assertEquals(2, asked)
        verifyJoins(1)
    }

    @Test
    fun `a call session removed by the server reports it to the call layer, not as a notice`() = runTest {
        val ends = collectCallEnds()
        repository.joinCall("ch-1", "Anna") { io.wolftown.kaiku.data.voice.RejoinVerdict.Allowed }
        advanceUntilIdle()

        wsEvents.emit(ServerEvent.VoiceRemoved(channelId = "ch-1", reason = "session_replaced"))
        advanceUntilIdle()
        runCurrent() // the collector runs in backgroundScope

        assertEquals(null, repository.currentChannelId.value)
        assertEquals(null, repository.endNotice.value)
        assertEquals(
            listOf(
                io.wolftown.kaiku.data.call.CallVoiceEnd(
                    0L,
                    io.wolftown.kaiku.data.call.VoiceEnd.Removed(VoiceRemovedReason.SessionReplaced),
                )
            ),
            ends,
        )
        verify(exactly = 0) { webSocket.send(ClientEvent.VoiceLeave("ch-1")) }
    }

    @Test
    fun `leaving a call session reports Left and the call's name goes to the notification`() = runTest {
        val ends = collectCallEnds()
        repository.joinCall("ch-1", "Anna") { io.wolftown.kaiku.data.voice.RejoinVerdict.Allowed }
        advanceUntilIdle()
        verify { VoiceCallService.start(any(), "ch-1", "Anna", true) }

        repository.leaveChannel()
        runCurrent()
        assertEquals(
            listOf(io.wolftown.kaiku.data.call.CallVoiceEnd(0L, io.wolftown.kaiku.data.call.VoiceEnd.Left)),
            ends,
        )
    }

    @Test
    fun `a give-up of a held join offers Rejoin`() = runTest {
        socketDown()
        repository.startJoin("ch-1")
        runCurrent()
        repository.toggleMute()

        advanceTimeBy(60_000); runCurrent()

        // Nothing ever went out; the call is over, with the Rejoin action and the user's mute choice.
        // It never connected, so it says "Couldn't connect".
        verifyNoVoiceFrames()
        assertEquals(null, repository.currentChannelId.value)
        assertEquals(VoiceEndNotice.RejoinFailed("ch-1", wasMuted = true, neverConnected = true), repository.endNotice.value)
        assertEquals(null, repository.error.value)
    }

    @Test
    fun `voice_removed during the first join ends it and says why`() = runTest {
        socketDown()
        repository.startJoin("ch-1")
        runCurrent()

        repository.handleServerEventNow("ch-1", ServerEvent.VoiceRemoved(channelId = "ch-1", reason = "banned"))
        socketUp()
        advanceTimeBy(60_000); runCurrent()

        verifyNoVoiceFrames()
        assertEquals(null, repository.currentChannelId.value)
        assertEquals(VoiceEndNotice.Removed("ch-1", VoiceRemovedReason.Banned), repository.endNotice.value)
        assertEquals(null, repository.error.value)
    }

    @Test
    fun `a first join that fails after its voice_join leaves the channel again`() = runTest {
        coEvery { webRtcManager.createPublisherOffer(any()) } throws IllegalStateException("no publisher")

        repository.startJoin("ch-1")
        advanceUntilIdle()

        // The server got our voice_join, so it also gets the voice_leave.
        verifyJoins(1)
        verify(exactly = 1) { webSocket.send(ClientEvent.VoiceLeave("ch-1")) }
        assertEquals(null, repository.currentChannelId.value)
        assertEquals(R.string.voice_join_failed, repository.error.value)
        assertEquals(null, repository.endNotice.value)
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
    }

    @Test
    fun `a rejoin attempt cancelled from inside is a failed attempt, not the end of the owner`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        var calls = 0
        coEvery { webRtcManager.createSubscriberPeerConnection(any()) } coAnswers {
            // E.g. the HTTP client behind the ICE server fetch was cancelled.
            if (++calls == 1) throw kotlinx.coroutines.CancellationException("stray")
            firstArg<SessionGuard>().runIfCurrent {}
        }
        reconnect()
        advanceTimeBy(1_000); runCurrent()
        assertEquals(VoiceLinkState.Rejoining(2), repository.linkState.value)

        advanceTimeBy(3_000); runCurrent()
        verifyJoins(2)
        setPublisher(true)
        runCurrent()
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
        assertEquals("ch-1", repository.currentChannelId.value)
    }

    @Test
    fun `leave runs its teardown to the end even if its caller is cancelled meanwhile`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        reconnect()
        // A rejoin attempt is in a native step that does not stop for cancellation.
        val gate = kotlinx.coroutines.CompletableDeferred<Unit>()
        coEvery { webRtcManager.createSubscriberPeerConnection(any()) } coAnswers {
            kotlinx.coroutines.withContext(kotlinx.coroutines.NonCancellable) { gate.await() }
            firstArg<SessionGuard>().runIfCurrent {}
        }
        advanceTimeBy(1_000); runCurrent()

        val leaver = backgroundScope.launch { repository.leaveChannel() }
        runCurrent()
        // The screen that asked for the leave goes away while it waits for the attempt.
        leaver.cancel()
        runCurrent()
        assertEquals("ch-1", repository.currentChannelId.value)
        gate.complete(Unit)
        runCurrent()

        assertEquals(null, repository.currentChannelId.value)
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
        verify(atLeast = 1) { VoiceCallService.stop(any()) }
        verifyJoins(1)
    }

    // -- Locks and WebRTC's own thread ------------------------------------------

    @Test
    fun `a mute toggle does not make a WebRTC callback wait for the session lock`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        // Like AudioTrack.setEnabled: it returns only once WebRTC's signalling
        // thread got to it. That thread is just delivering an ICE candidate,
        // which goes to the peer through the repository.
        var candidateDelivered = false
        every { webRtcManager.setMuted(any()) } answers {
            val signallingThread = Thread {
                onPublisherIceSlot.captured.invoke("""{"candidate":"c0","sdpMLineIndex":0,"sdpMid":"0"}""")
            }
            signallingThread.start()
            signallingThread.join(3_000)
            candidateDelivered = !signallingThread.isAlive
        }

        repository.toggleMute()

        // With the session lock held across setEnabled the two threads wait
        // for each other for good (on a device: a frozen app).
        assertTrue("the callback had to wait for the mute toggle", candidateDelivered)
        assertTrue(repository.isMuted.value)
        verify(exactly = 1) { webSocket.send(ClientEvent.VoiceMute("ch-1")) }
        verify { webSocket.send(match<ClientEvent.VoiceIceCandidate> { it.candidate.contains("c0") }) }
    }

    @Test
    fun `the microphone follows the last of two mute toggles that cross`() = runTest {
        trackRtcMute()
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        // A second toggle (the notification's Mute action) arrives while the
        // first one is on its way to the microphone track.
        var second: Thread? = null
        every { webRtcManager.setMuted(any()) } answers {
            val toTrack = firstArg<Boolean>()
            if (second == null) {
                second = Thread { repository.toggleMute() }.also {
                    it.start()
                    // It can decide (and tell the server) at once; it reaches the track after us.
                    it.join(300)
                }
            }
            rtcMuted = toTrack
        }

        repository.toggleMute()
        second!!.join(5_000)

        // Muted, then unmuted: both layers and the server end up unmuted.
        assertFalse(repository.isMuted.value)
        assertFalse(rtcMuted)
        io.mockk.verifyOrder {
            webSocket.send(ClientEvent.VoiceMute("ch-1"))
            webSocket.send(ClientEvent.VoiceUnmute("ch-1"))
        }
    }

    // -- The call service --------------------------------------------------------

    @Test
    fun `the call service starts at the tap, also for a held join, and once per session`() = runTest {
        socketDown()
        repository.startJoin("ch-1")
        runCurrent()

        // Held: nothing was sent, but the service is up. It was started right
        // after the tap, while the app is in the foreground; when the socket
        // is finally there, Android may not allow it any more.
        verifyNoVoiceFrames()
        verify(exactly = 1) { VoiceCallService.start(any(), "ch-1", any(), false) }

        socketUp()
        runCurrent()
        verifyJoins(1)
        reconnect()
        advanceTimeBy(1_000); runCurrent()
        verifyJoins(2)

        // Never stopped or started again between the join and the rejoin.
        verify(exactly = 1) { VoiceCallService.start(any(), any(), any(), any()) }
        verify(exactly = 0) { VoiceCallService.stop(any()) }
    }

    @Test
    fun `a call service that may not be started ends the join with its own message`() = runTest {
        // What Android 12+ throws for a foreground service start from the background.
        every { VoiceCallService.start(any(), any(), any(), any()) } throws
            IllegalStateException("startForegroundService() not allowed")

        repository.startJoin("ch-1")
        advanceUntilIdle()

        assertEquals(null, repository.currentChannelId.value)
        assertEquals(R.string.voice_start_failed, repository.error.value)
        assertEquals(null, repository.endNotice.value)
        assertEquals(VoiceLinkState.Stable, repository.linkState.value)
        // Nothing reached the server, the microphone was never opened, and
        // what the set-up had created is closed again.
        verifyNoVoiceFrames()
        coVerify(exactly = 0) { webRtcManager.createPublisherOffer(any()) }
        verify(atLeast = 1) { webRtcManager.closePeerConnections() }
    }

    @Test
    fun `a join whose set-up fails never starts the call service`() = runTest {
        coEvery { webRtcManager.createSubscriberPeerConnection(any()) } throws
            java.io.IOException("no ICE servers")

        repository.startJoin("ch-1")
        advanceUntilIdle()

        assertEquals(R.string.voice_join_failed, repository.error.value)
        assertEquals(null, repository.currentChannelId.value)
        // Nothing to stop before it reached the foreground.
        verify(exactly = 0) { VoiceCallService.start(any(), any(), any(), any()) }
    }

    @Test
    fun `a call service that reports a failed start during a held join ends it cleanly`() = runTest {
        val serviceEvents = MutableSharedFlow<VoiceServiceEvent>(extraBufferCapacity = 5)
        every { voiceServiceEvents.events } returns serviceEvents
        socketDown()
        repository.startJoin("ch-1")
        runCurrent()

        serviceEvents.emit(VoiceServiceEvent.StartFailed)
        runCurrent()
        socketUp()
        advanceTimeBy(120_000); runCurrent()

        assertEquals(null, repository.currentChannelId.value)
        assertEquals(R.string.voice_start_failed, repository.error.value)
        assertEquals(null, repository.endNotice.value)
        verifyNoVoiceFrames()
        verify(atLeast = 1) { VoiceCallService.stop(any()) }
    }

    @Test
    fun `a logout during a removal's teardown leaves no notice behind`() = runTest {
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        // The logout (it leaves the channel) arrives while the removal tears the call down.
        var loggedOut = false
        every { VoiceCallService.stop(any()) } answers {
            if (!loggedOut) {
                loggedOut = true
                backgroundScope.launch(start = kotlinx.coroutines.CoroutineStart.UNDISPATCHED) {
                    repository.leaveChannel()
                }
            }
        }

        wsEvents.emit(ServerEvent.VoiceRemoved(channelId = "ch-1", reason = "banned"))
        runCurrent()
        advanceTimeBy(1_000); runCurrent()

        assertTrue(loggedOut)
        // The removal belongs to the account that just logged out.
        assertEquals(null, repository.endNotice.value)
        assertEquals(null, repository.currentChannelId.value)
    }

    @Test
    fun `a session end cannot slip between the guard check and the install`() = runTest {
        recordWebRtcAndSocket()
        repository.joinChannel("ch-1")
        advanceUntilIdle()
        var removalBlocked = false
        // voice_removed arrives on another thread while the PC is installed.
        val removal = Thread {
            repository.handleServerEventNow(
                "ch-1", ServerEvent.VoiceRemoved(channelId = "ch-1", reason = "kicked")
            )
            log += "REMOVED"
        }
        coEvery { webRtcManager.createSubscriberPeerConnection(any()) } coAnswers {
            firstArg<SessionGuard>().runIfCurrent {
                removal.start()
                removal.join(300)
                removalBlocked = removal.isAlive
                log += "createSub"
            }
        }
        reconnect()
        advanceTimeBy(1_000); runCurrent()
        // The removal goes through once the install released the lock. When
        // its thread is done, its teardown is queued on the test scheduler.
        removal.join(5_000)
        assertFalse("the removal never got through", removal.isAlive)
        advanceUntilIdle()

        // The removal waited for the install, so the teardown closed that PC,
        // and no voice_join went out after it.
        assertTrue(removalBlocked)
        assertSessionEndWon("REMOVED")
    }
}
