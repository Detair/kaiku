package io.wolftown.kaiku.push

import io.mockk.coEvery
import io.mockk.coVerify
import io.mockk.every
import io.mockk.mockk
import io.wolftown.kaiku.data.auth.RefreshResult
import io.wolftown.kaiku.data.auth.TokenRefresher
import io.wolftown.kaiku.data.local.TokenStorage
import io.wolftown.kaiku.testutil.InMemorySharedPreferences
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

class CallWakeProcessorTest {

    private val ch = "0f8fad5b-d9cb-469f-a165-70867728950e"
    private val callA = "6f1c2a3b-4d5e-4f60-8a7b-9c0d1e2f3a4b"
    private val callB = "1b2c3d4e-5f60-4a7b-8c9d-0e1f2a3b4c5d"
    private val bob = "7a8b9c0d-1e2f-4a3b-8c4d-5e6f7a8b9c0d"
    private val server = "https://kaiku.example"
    private val owner = WakeOwner("me", server)

    private var clock = 1_000_000L
    private val tokenStorage: TokenStorage = mockk()
    private val refresher: TokenRefresher = mockk()
    private val names: NotificationTitleResolver = mockk()
    private val store = PrefsCallNotificationStore(InMemorySharedPreferences()) { clock }
    private val sink = FakeCallSink()

    private var generation = 1L
    private var refreshToken: String? = "refresh"
    private var userId: String? = "me"

    // The call owner behind the door, as in a process a push woke up: nobody restored the
    // session, the stored account counts. Its actor runs in place (unconfined).
    private val sessions = io.wolftown.kaiku.data.session.SessionGeneration(
        { io.wolftown.kaiku.data.local.AuthSession.LoggedOut },
        { userId?.takeIf { refreshToken != null } },
    )
    private val callScope = kotlinx.coroutines.CoroutineScope(
        kotlinx.coroutines.SupervisorJob() + kotlinx.coroutines.test.UnconfinedTestDispatcher()
    )
    private val calls = io.wolftown.kaiku.data.call.CallController(
        api = mockk(relaxed = true),
        voice = mockk(relaxed = true) { every { callEnds } returns kotlinx.coroutines.flow.MutableSharedFlow() },
        webSocket = mockk(relaxed = true) { every { events } returns kotlinx.coroutines.flow.MutableSharedFlow() },
        sessions = sessions,
        notifier = SocketCallNotifier(sink, store) { clock },
        directory = object : io.wolftown.kaiku.data.call.CallDirectory {
            override fun nameOf(channelId: String, userId: String): String? = null
            override fun titleOf(channelId: String): String? = null
        },
        clock = { clock },
        voiceScope = callScope,
        wallClock = { clock },
    )
    private val processor = CallWakeProcessor(tokenStorage, refresher, names, store, calls).also { it.now = { clock } }
    private val intake = CallWakeIntake(tokenStorage, store).also { it.now = { clock } }

    /** Records call notifications per channel the way the system shows them (same key = replaced). */
    class FakeCallSink : CallNotificationSink {
        val shown = linkedMapOf<String, CallNotification>()
        val posts = mutableListOf<CallNotification>()
        val cancelled = mutableListOf<String>()
        var disabled = false
        var beforePost: () -> Unit = {}

        override fun showCall(prepare: () -> CallNotification?): ShowResult {
            beforePost()
            val n = prepare() ?: return ShowResult.REFUSED
            if (disabled) return ShowResult.DISABLED
            shown[n.channelId] = n
            posts += n
            return ShowResult.POSTED
        }

        /** Runs as a removal begins (where another thread could end the session). */
        var beforeCancel: () -> Unit = {}

        override fun cancelCall(channelId: String) {
            beforeCancel()
            cancelled += channelId
            shown.remove(channelId)
        }

        override fun cancelCallIf(channelId: String, check: () -> Boolean) {
            beforeCancel()
            if (!check()) return
            cancelled += channelId
            shown.remove(channelId)
        }

        var cancelledAll = 0

        override fun cancelAllCalls() {
            cancelledAll++
            shown.clear()
        }
    }

    @Before
    fun setUp() {
        every { tokenStorage.getRefreshToken() } answers { refreshToken }
        every { tokenStorage.getUserId() } answers { userId }
        every { tokenStorage.getServerUrl() } returns server
        every { tokenStorage.getSessionGeneration() } answers { generation }
        coEvery { refresher.ensureFresh(any()) } returns RefreshResult.SUCCESS
        coEvery { names.lookupCaller(ch, bob) } returns CallerLookup.Found("Bob")
    }

    private fun ringing(callId: String = callA) =
        WakeSignal(WakeKind.CALL, ch, 1, CallInfo(callId, bob, CallState.RINGING))

    private fun ended(reason: CallEndReason?, callId: String = callA) =
        WakeSignal(WakeKind.CALL, ch, 1, CallInfo(callId, bob, CallState.ENDED, reason))

    /** A ringing wake as the scheduler handles it: intake, then the work. */
    private suspend fun ring(callId: String = callA, isStopped: () -> Boolean = { false }): CallOutcome {
        intake.accept(ringing(callId))
        return processor.process(ringing(callId), owner, isStopped)
    }

    private fun missed(callId: String = callA, name: String? = "Bob") =
        CallNotification("me", ch, callId, CallKind.MISSED, name)

    @Test
    fun `ringing posts the incoming call with the caller name`() = runTest {
        assertEquals(CallOutcome.INCOMING, ring())

        assertEquals(CallNotification("me", ch, callA, CallKind.INCOMING, "Bob", ringingSinceMs = clock, callerId = bob), sink.shown[ch])
        coVerify { names.lookupCaller(ch, bob) }
    }

    @Test
    fun `ended no_answer replaces the call with a missed call`() = runTest {
        ring()

        assertEquals(CallOutcome.MISSED, processor.process(ended(CallEndReason.NO_ANSWER), owner))

        assertEquals(missed(), sink.shown[ch])
        assertEquals(1, sink.shown.size)
        assertEquals(CallPhase.MISSED, store.shown("me", ch)?.phase)
    }

    @Test
    fun `ended cancelled shows a missed call`() = runTest {
        ring()

        assertEquals(CallOutcome.MISSED, processor.process(ended(CallEndReason.CANCELLED), owner))

        assertEquals(CallKind.MISSED, sink.shown[ch]?.kind)
    }

    @Test
    fun `ended all_declined removes the call and leaves a tombstone`() = runTest {
        ring()

        assertEquals(CallOutcome.CANCELLED, processor.process(ended(CallEndReason.ALL_DECLINED), owner))

        assertEquals(listOf(ch), sink.cancelled)
        assertTrue(sink.shown.isEmpty())
        assertEquals(ShownCall(callA, CallPhase.ENDED, clock), store.shown("me", ch))
    }

    @Test
    fun `ended last_left removes the call notification`() = runTest {
        ring()

        assertEquals(CallOutcome.CANCELLED, processor.process(ended(CallEndReason.LAST_LEFT), owner))

        assertEquals(listOf(ch), sink.cancelled)
        assertTrue(sink.shown.isEmpty())
        assertEquals(CallPhase.ENDED, store.shown("me", ch)?.phase)
    }

    @Test
    fun `reordered ringing after the call ended is not accepted again`() = runTest {
        ring()
        processor.process(ended(CallEndReason.ALL_DECLINED), owner)

        assertFalse(intake.accept(ringing()))
        assertEquals(CallOutcome.IGNORED, processor.process(ringing(), owner))
        assertEquals(CallOutcome.IGNORED, processor.process(ended(CallEndReason.NO_ANSWER), owner))

        assertTrue(sink.shown.isEmpty())
        assertEquals(1, sink.posts.size)
    }

    @Test
    fun `ended for another call id is ignored`() = runTest {
        ring(callA)

        assertEquals(CallOutcome.IGNORED, processor.process(ended(CallEndReason.NO_ANSWER, callB), owner))
        assertEquals(CallOutcome.IGNORED, processor.process(ended(CallEndReason.ALL_DECLINED, callB), owner))

        assertEquals(CallKind.INCOMING, sink.shown[ch]?.kind)
        assertEquals(callA, sink.shown[ch]?.callId)
        assertTrue(sink.cancelled.isEmpty())
    }

    @Test
    fun `ended no_answer with no call stored shows the missed call`() = runTest {
        // Offline during the ringing; the collapse key kept only the ended.
        assertEquals(CallOutcome.MISSED, processor.process(ended(CallEndReason.NO_ANSWER), owner))

        assertEquals(listOf(missed()), sink.posts)
        assertEquals(CallPhase.MISSED, store.shown("me", ch)?.phase)
    }

    @Test
    fun `ended cancelled with no call stored shows the missed call`() = runTest {
        assertEquals(CallOutcome.MISSED, processor.process(ended(CallEndReason.CANCELLED), owner))
        assertEquals(listOf(missed()), sink.posts)
    }

    @Test
    fun `ended all_declined with no call stored leaves only a tombstone`() = runTest {
        assertEquals(CallOutcome.CANCELLED, processor.process(ended(CallEndReason.ALL_DECLINED), owner))

        assertTrue(sink.posts.isEmpty())
        assertFalse(intake.accept(ringing()))
    }

    @Test
    fun `ended for a stored tombstone is ignored`() = runTest {
        store.setShown("me", ch, ShownCall(callA, CallPhase.ENDED, clock))

        assertEquals(CallOutcome.IGNORED, processor.process(ended(CallEndReason.NO_ANSWER), owner))

        assertTrue(sink.posts.isEmpty())
    }

    @Test
    fun `ringing with a new call id replaces the old call`() = runTest {
        ring(callA)

        assertEquals(CallOutcome.INCOMING, ring(callB))

        assertEquals(callB, sink.shown[ch]?.callId)
        assertEquals(CallOutcome.IGNORED, processor.process(ended(CallEndReason.NO_ANSWER, callA), owner))
        assertEquals(CallOutcome.MISSED, processor.process(ended(CallEndReason.NO_ANSWER, callB), owner))
        assertEquals(missed(callB), sink.shown[ch])
    }

    @Test
    fun `duplicate ended after a missed call posts nothing new`() = runTest {
        ring()
        processor.process(ended(CallEndReason.NO_ANSWER), owner)

        assertEquals(CallOutcome.IGNORED, processor.process(ended(CallEndReason.NO_ANSWER), owner))
        assertEquals(CallOutcome.IGNORED, processor.process(ringing(), owner))

        assertEquals(2, sink.posts.size)
        assertEquals(CallKind.MISSED, sink.shown[ch]?.kind)
    }

    @Test
    fun `ringing work without its accepted call posts nothing`() = runTest {
        // Only the intake makes a call current; a ringing for another stored call never posts.
        intake.accept(ringing(callB))

        assertEquals(CallOutcome.IGNORED, processor.process(ringing(callA), owner))

        assertTrue(sink.posts.isEmpty())
    }

    @Test
    fun `ringing older than the ring timeout posts nothing`() = runTest {
        intake.accept(ringing())
        clock += CallWakeProcessor.RING_MAX_AGE_MS + 1

        assertEquals(CallOutcome.IGNORED, processor.process(ringing(), owner))
        assertTrue(sink.posts.isEmpty())
        coVerify(exactly = 0) { names.lookupCaller(any(), any()) }

        // Its end still shows the missed call.
        assertEquals(CallOutcome.MISSED, processor.process(ended(CallEndReason.NO_ANSWER), owner))
    }

    @Test
    fun `ringing just within the ring timeout still posts`() = runTest {
        intake.accept(ringing())
        clock += CallWakeProcessor.RING_MAX_AGE_MS

        assertEquals(CallOutcome.INCOMING, processor.process(ringing(), owner))
    }

    @Test
    fun `unknown caller lookup uses the generic text`() = runTest {
        coEvery { names.lookupCaller(ch, bob) } returns CallerLookup.Unknown

        assertEquals(CallOutcome.INCOMING, ring())
        assertNull(sink.shown[ch]?.callerName)

        assertEquals(CallOutcome.MISSED, processor.process(ended(CallEndReason.NO_ANSWER), owner))
        assertEquals(missed(name = null), sink.shown[ch])
    }

    @Test
    fun `token refresh failing on the network still posts with the generic text`() = runTest {
        coEvery { refresher.ensureFresh(any()) } returns RefreshResult.NETWORK_ERROR

        assertEquals(CallOutcome.INCOMING, ring())

        assertNull(sink.shown[ch]?.callerName)
        coVerify(exactly = 0) { names.lookupCaller(any(), any()) }
    }

    @Test
    fun `no session posts nothing`() = runTest {
        refreshToken = null

        assertEquals(CallOutcome.NOT_LOGGED_IN, processor.process(ringing(), owner))
        assertEquals(CallOutcome.NOT_LOGGED_IN, processor.process(ended(CallEndReason.NO_ANSWER), owner))

        assertTrue(sink.posts.isEmpty())
        assertNull(store.shown("me", ch))
    }

    @Test
    fun `signed out user posts nothing`() = runTest {
        userId = null

        assertEquals(CallOutcome.NOT_LOGGED_IN, processor.process(ringing(), owner))

        assertTrue(sink.posts.isEmpty())
    }

    @Test
    fun `wake for another account posts nothing`() = runTest {
        assertEquals(CallOutcome.WRONG_ACCOUNT, processor.process(ended(CallEndReason.NO_ANSWER), WakeOwner("other", server)))
        assertEquals(
            CallOutcome.WRONG_ACCOUNT,
            processor.process(ended(CallEndReason.NO_ANSWER), WakeOwner("me", "https://elsewhere.example")),
        )

        assertTrue(sink.posts.isEmpty())
        assertNull(store.shown("me", ch))
        assertNull(store.shown("other", ch))
    }

    @Test
    fun `session ending during the name lookup posts nothing`() = runTest {
        intake.accept(ringing())
        coEvery { names.lookupCaller(ch, bob) } answers {
            generation = 2L
            CallerLookup.Found("Bob")
        }

        assertEquals(CallOutcome.NOT_LOGGED_IN, processor.process(ringing(), owner))

        assertTrue(sink.posts.isEmpty())
    }

    @Test
    fun `logout right before posting posts nothing`() = runTest {
        // As the token store does it: the session-end hook's advance, then the stored session goes.
        sink.beforePost = {
            sessions.advance()
            refreshToken = null
        }

        // Handed to the call owner, whose post is checked in one step with the posting.
        ring()

        assertTrue(sink.posts.isEmpty())
    }

    @Test
    fun `missed call is not posted for another account`() = runTest {
        ring()
        userId = "other"

        assertEquals(CallOutcome.WRONG_ACCOUNT, processor.process(ended(CallEndReason.NO_ANSWER), owner))

        assertEquals(CallKind.INCOMING, sink.shown[ch]?.kind)
    }

    @Test
    fun `stopped work posts nothing`() = runTest {
        assertEquals(CallOutcome.IGNORED, ring { true })
        assertTrue(sink.posts.isEmpty())
    }

    @Test
    fun `unknown call state is ignored`() = runTest {
        val signal = WakeSignal(WakeKind.CALL, ch, 1, CallInfo(callA, bob, CallState.UNKNOWN))
        assertEquals(CallOutcome.IGNORED, processor.process(signal, owner))
        assertTrue(sink.posts.isEmpty())
    }

    @Test
    fun `ended with unknown or missing reason is ignored`() = runTest {
        ring()

        assertEquals(CallOutcome.IGNORED, processor.process(ended(CallEndReason.UNKNOWN), owner))
        assertEquals(CallOutcome.IGNORED, processor.process(ended(null), owner))

        assertEquals(CallKind.INCOMING, sink.shown[ch]?.kind)
        assertTrue(sink.cancelled.isEmpty())
    }

    @Test
    fun `signal without call info is ignored`() = runTest {
        assertEquals(CallOutcome.IGNORED, processor.process(WakeSignal(WakeKind.CALL, ch, 1), owner))
        assertTrue(sink.posts.isEmpty())
    }

    @Test
    fun `disabled notifications keep the accepted call for its end`() = runTest {
        sink.disabled = true

        // The call owner knows the ring all the same (the call screen shows it while the app is open).
        assertEquals(CallOutcome.INCOMING, ring())

        assertEquals(CallPhase.RINGING, store.shown("me", ch)?.phase)
    }

    @Test
    fun `ended for an accepted ringing whose work was replaced shows the missed call`() = runTest {
        // The ringing work never ran: the ended wake replaced it.
        intake.accept(ringing())

        assertEquals(CallOutcome.MISSED, processor.process(ended(CallEndReason.NO_ANSWER), owner))

        assertEquals(listOf(missed()), sink.posts)
    }

    @Test
    fun `ended while the ringing work resolves the name leaves no ringing behind`() = runTest {
        intake.accept(ringing())
        var stopped = false
        var nested = false
        coEvery { names.lookupCaller(ch, bob) } coAnswers {
            if (!nested) {
                nested = true
                // The ended wake arrives and replaces the still running ringing work.
                assertEquals(CallOutcome.MISSED, processor.process(ended(CallEndReason.NO_ANSWER), owner))
                stopped = true
            }
            CallerLookup.Found("Bob")
        }

        assertEquals(CallOutcome.IGNORED, processor.process(ringing(), owner) { stopped })

        assertEquals(listOf(missed()), sink.posts)
    }

    @Test
    fun `ringing still running after its missed call posts nothing even if not stopped`() = runTest {
        intake.accept(ringing())
        var nested = false
        coEvery { names.lookupCaller(ch, bob) } coAnswers {
            if (!nested) {
                nested = true
                processor.process(ended(CallEndReason.NO_ANSWER), owner)
            }
            CallerLookup.Found("Bob")
        }

        assertEquals(CallOutcome.IGNORED, processor.process(ringing(), owner))

        assertEquals(listOf(missed()), sink.posts)
    }

    @Test
    fun `accepting a newer ringing makes the older call's end ignored`() = runTest {
        intake.accept(ringing(callA))
        intake.accept(ringing(callB))

        assertEquals(CallOutcome.IGNORED, processor.process(ended(CallEndReason.NO_ANSWER, callA), owner))
        assertTrue(sink.posts.isEmpty())
    }

    @Test
    fun `ended still shows the missed call after a duplicate ringing was rejected`() = runTest {
        assertTrue(intake.accept(ringing()))
        assertTrue(intake.accept(ended(CallEndReason.NO_ANSWER)))
        assertFalse(intake.accept(ringing()))

        assertEquals(CallOutcome.IGNORED, processor.process(ringing(), owner))
        assertEquals(CallOutcome.MISSED, processor.process(ended(CallEndReason.NO_ANSWER), owner))

        assertEquals(listOf(missed()), sink.posts)
    }

    @Test
    fun `accepted ended with nothing stored before shows the missed call`() = runTest {
        assertTrue(intake.accept(ended(CallEndReason.CANCELLED)))

        assertEquals(CallOutcome.MISSED, processor.process(ended(CallEndReason.CANCELLED), owner))

        assertEquals(listOf(missed()), sink.posts)
    }

    @Test
    fun `all_declined after intake marked the call ending cancels it`() = runTest {
        ring()
        intake.accept(ended(CallEndReason.ALL_DECLINED))

        assertEquals(CallOutcome.CANCELLED, processor.process(ended(CallEndReason.ALL_DECLINED), owner))

        assertEquals(listOf(ch), sink.cancelled)
        assertEquals(CallPhase.ENDED, store.shown("me", ch)?.phase)
    }

    @Test
    fun `stopped all_declined work changes nothing`() = runTest {
        ring()

        assertEquals(
            CallOutcome.IGNORED,
            processor.process(ended(CallEndReason.ALL_DECLINED), owner) { true },
        )

        assertTrue(sink.cancelled.isEmpty())
        assertEquals(CallPhase.RINGING, store.shown("me", ch)?.phase)
    }

    @Test
    fun `stale ringing of another call does not block its successor's missed call`() = runTest {
        intake.accept(ringing(callB))
        clock += CallRules.TRANSIENT_MAX_AGE_MS + 1

        assertEquals(CallOutcome.MISSED, processor.process(ended(CallEndReason.NO_ANSWER, callA), owner))

        assertEquals(listOf(missed(callA)), sink.posts)
    }

    @Test
    fun `missed call is not recorded over a call the intake replaced meanwhile`() = runTest {
        ring(callA)
        // A new call rings while the missed call of the old one is about to be posted.
        sink.beforePost = { intake.accept(ringing(callB)) }

        processor.process(ended(CallEndReason.NO_ANSWER, callA), owner)

        assertEquals(ShownCall(callB, CallPhase.RINGING, clock), store.shown("me", ch))
        assertEquals(1, sink.posts.size)
    }

    @Test
    fun `caller found without a name uses the generic text`() = runTest {
        coEvery { names.lookupCaller(ch, bob) } returns CallerLookup.Found(null)

        assertEquals(CallOutcome.INCOMING, ring())

        assertNull(sink.shown[ch]?.callerName)
    }

    @Test
    fun `ringing for a DM that is not the user's posts and records nothing`() = runTest {
        coEvery { names.lookupCaller(ch, bob) } returns CallerLookup.NotMember

        assertEquals(CallOutcome.NOT_MEMBER, ring())

        assertTrue(sink.posts.isEmpty())
        assertNull(store.shown("me", ch))
    }

    @Test
    fun `missed call for a DM that is not the user's posts and records nothing`() = runTest {
        coEvery { names.lookupCaller(ch, bob) } returns CallerLookup.NotMember
        assertTrue(intake.accept(ended(CallEndReason.NO_ANSWER)))

        assertEquals(CallOutcome.NOT_MEMBER, processor.process(ended(CallEndReason.NO_ANSWER), owner))

        assertTrue(sink.posts.isEmpty())
        assertNull(store.shown("me", ch))
    }

    @Test
    fun `missed call with nothing stored for a DM that is not the user's posts nothing`() = runTest {
        coEvery { names.lookupCaller(ch, bob) } returns CallerLookup.NotMember

        assertEquals(CallOutcome.NOT_MEMBER, processor.process(ended(CallEndReason.CANCELLED), owner))

        assertTrue(sink.posts.isEmpty())
        assertNull(store.shown("me", ch))
    }

    @Test
    fun `unknown caller lookup still posts the generic missed call`() = runTest {
        coEvery { names.lookupCaller(ch, bob) } returns CallerLookup.Unknown

        assertEquals(CallOutcome.MISSED, processor.process(ended(CallEndReason.NO_ANSWER), owner))

        assertEquals(listOf(missed(name = null)), sink.posts)
    }

    // -- A missed call is claimed only on knowledge -------------------------------------------

    /** A process that knows nothing of earlier calls: what an earlier one did is only in the store. */
    private fun freshProcessor(
        socketEvents: kotlinx.coroutines.flow.MutableSharedFlow<io.wolftown.kaiku.data.ws.ServerEvent> = kotlinx.coroutines.flow.MutableSharedFlow(),
    ): CallWakeProcessor {
        val owner = io.wolftown.kaiku.data.call.CallController(
            api = mockk(relaxed = true),
            voice = mockk(relaxed = true) { every { callEnds } returns kotlinx.coroutines.flow.MutableSharedFlow() },
            webSocket = mockk(relaxed = true) {
                every { events } returns socketEvents
                every { authenticatedSocket } returns kotlinx.coroutines.flow.MutableStateFlow(1L)
            },
            sessions = io.wolftown.kaiku.data.session.SessionGeneration(
                { io.wolftown.kaiku.data.local.AuthSession.LoggedOut },
                { userId?.takeIf { refreshToken != null } },
            ),
            notifier = SocketCallNotifier(sink, store) { clock },
            directory = object : io.wolftown.kaiku.data.call.CallDirectory {
                override fun nameOf(channelId: String, userId: String): String? = null
                override fun titleOf(channelId: String): String? = null
            },
            clock = { clock },
            voiceScope = callScope,
            wallClock = { clock },
        ).also { it.start() }
        return CallWakeProcessor(tokenStorage, refresher, names, store, owner).also { it.now = { clock } }
    }

    @Test
    fun `a late end whose ring is over here, rung by a process that is gone, is missed when nobody answered`() = runTest {
        ring()
        // The ring's 100 s pass in a process that is then gone; the end comes late.
        clock += 120_000
        intake.accept(ended(CallEndReason.NO_ANSWER))
        freshProcessor().process(ended(CallEndReason.NO_ANSWER), owner)

        assertEquals(missed(), sink.posts.last())
    }

    @Test
    fun `a late end that says somebody answered, rung by a process that is gone, shows nothing`() = runTest {
        ring()
        clock += 120_000
        intake.accept(ended(CallEndReason.LAST_LEFT))
        freshProcessor().process(ended(CallEndReason.LAST_LEFT), owner)

        assertTrue(sink.posts.none { it.kind == CallKind.MISSED })
    }

    // -- An earlier call of the conversation does not hide a new call's end ---------------------

    private val tenMinutes = 10 * 60 * 1000L

    /** The end push of [callB], which never rang here, as the scheduler hands it on: intake, then the work. */
    private suspend fun endOfNewCall(reason: CallEndReason = CallEndReason.NO_ANSWER): CallOutcome? {
        if (!intake.accept(ended(reason, callB))) return null
        return processor.process(ended(reason, callB), owner)
    }

    @Test
    fun `a call nobody answered is a missed call although the conversation's last call was missed long ago`() = runTest {
        store.setShown("me", ch, ShownCall(callA, CallPhase.MISSED, clock - 30L * 24 * 60 * 60 * 1000))
        assertEquals(CallOutcome.MISSED, endOfNewCall())
        assertEquals(listOf(missed(callB)), sink.posts)
        // Once: its duplicate end changes nothing.
        assertEquals(null, endOfNewCall())
        assertEquals(1, sink.posts.size)
    }

    @Test
    fun `a call nobody answered is a missed call although the conversation's last call ended ten minutes ago`() = runTest {
        store.setShown("me", ch, ShownCall(callA, CallPhase.ENDED, clock - tenMinutes))
        assertEquals(CallOutcome.MISSED, endOfNewCall())
        assertEquals(listOf(missed(callB)), sink.posts)
        assertEquals(null, endOfNewCall())
        assertEquals(1, sink.posts.size)
    }

    @Test
    fun `an earlier call of the conversation that answered ends shows nothing for a new call that somebody answered`() = runTest {
        store.setShown("me", ch, ShownCall(callA, CallPhase.MISSED, clock - tenMinutes))
        assertEquals(CallOutcome.CANCELLED, endOfNewCall(CallEndReason.LAST_LEFT))
        assertTrue(sink.posts.isEmpty())
    }

    @Test
    fun `the end of another call is ignored while an earlier call of the conversation still rings here`() = runTest {
        // One call per conversation: while call A rings here, the end of call B (never rung here)
        // is not taken; A's own end, or its ring's 100 s, decide about A.
        ring(callA)
        clock += 30_000
        assertEquals(null, endOfNewCall())
        assertEquals(1, sink.posts.size)
        assertEquals(CallKind.INCOMING, sink.posts.single().kind)
    }

    @Test
    fun `a busy ring this user declined on another device shows no missed call in a later process`() = runTest {
        val ch2 = "2c3d4e5f-6a7b-4c8d-9e0f-1a2b3c4d5e6f"
        coEvery { names.lookupCaller(any(), any()) } returns CallerLookup.Found("Bob")
        val socket = kotlinx.coroutines.flow.MutableSharedFlow<io.wolftown.kaiku.data.ws.ServerEvent>()
        val first = freshProcessor(socket)
        // A call rings here; a second call of another conversation comes while it does (busy).
        intake.accept(ringing(callA))
        first.process(ringing(callA), owner)
        val ringB = WakeSignal(WakeKind.CALL, ch2, 1, CallInfo(callB, bob, CallState.RINGING))
        intake.accept(ringB)
        first.process(ringB, owner)
        assertEquals(listOf(CallKind.INCOMING), sink.posts.map { it.kind })
        // This user declines the second call on the PC; the connection says so.
        socket.emit(io.wolftown.kaiku.data.ws.ServerEvent.Ready("me"))
        socket.emit(io.wolftown.kaiku.data.ws.ServerEvent.CallDeclined(ch2, callB, "me"))

        // The process is gone; nobody else answers, and the end push comes to a new one.
        val endB = WakeSignal(WakeKind.CALL, ch2, 1, CallInfo(callB, bob, CallState.ENDED, CallEndReason.NO_ANSWER))
        if (intake.accept(endB)) freshProcessor().process(endB, owner)
        assertTrue("a call this user declined shows as missed: ${sink.posts}", sink.posts.none { it.kind == CallKind.MISSED })
    }

    // -- A conversation that already had a call: the busy ring's end -------------------------------

    private val ch2 = "2c3d4e5f-6a7b-4c8d-9e0f-1a2b3c4d5e6f"
    private val callOld = "3d4e5f6a-7b8c-4d9e-8f0a-1b2c3d4e5f6a"

    /**
     * Process 1: conversation [ch2] holds an earlier call stored as [earlier] with its notification up;
     * a call rings here (ch), and call B rings in ch2 over the connection only, so it is a busy ring.
     * [then] is what the connection says about B next. Returns the connection's events.
     */
    private suspend fun busyRingInAChatWithAnEarlierCall(
        earlier: CallPhase,
        then: List<io.wolftown.kaiku.data.ws.ServerEvent>,
    ) {
        coEvery { names.lookupCaller(any(), any()) } returns CallerLookup.Found("Bob")
        store.setShown("me", ch2, ShownCall(callOld, earlier, clock - 10 * 60 * 1000L))
        val oldNotice = CallNotification("me", ch2, callOld, CallKind.MISSED, "Bob")
        sink.shown[ch2] = oldNotice
        val socket = kotlinx.coroutines.flow.MutableSharedFlow<io.wolftown.kaiku.data.ws.ServerEvent>()
        val first = freshProcessor(socket)
        intake.accept(ringing(callA))
        first.process(ringing(callA), owner)
        socket.emit(io.wolftown.kaiku.data.ws.ServerEvent.Ready("me"))
        socket.emit(io.wolftown.kaiku.data.ws.ServerEvent.IncomingCall(ch2, callB, bob, "bob"))
        then.forEach { socket.emit(it) }
    }

    /** Process 2 (the first one is gone): B's end push arrives. */
    private suspend fun endPushOfBInANewProcess() {
        val endB = WakeSignal(WakeKind.CALL, ch2, 1, CallInfo(callB, bob, CallState.ENDED, CallEndReason.NO_ANSWER))
        if (intake.accept(endB)) freshProcessor().process(endB, owner)
    }

    @Test
    fun `a busy ring declined or answered elsewhere in a chat that had a call shows no missed call in a later process`() = runTest {
        for (earlier in listOf(CallPhase.MISSED, CallPhase.ENDED)) {
            for (handled in listOf(
                io.wolftown.kaiku.data.ws.ServerEvent.CallDeclined(ch2, callB, "me"),
                io.wolftown.kaiku.data.ws.ServerEvent.CallParticipantJoined(ch2, callB, "me", "me"),
            )) {
                sink.posts.clear()
                store.clearUser("me")
                busyRingInAChatWithAnEarlierCall(earlier, listOf(handled))
                endPushOfBInANewProcess()
                assertTrue(
                    "$earlier, $handled: a call this user handled shows as missed: ${sink.posts}",
                    sink.posts.none { it.kind == CallKind.MISSED && it.callId == callB },
                )
                // The earlier call's notice is untouched.
                assertEquals("$earlier, $handled", callOld, sink.shown[ch2]?.callId)
            }
        }
    }

    @Test
    fun `a busy ring nobody answered in a chat that had a call is one missed call`() = runTest {
        for (earlier in listOf(CallPhase.MISSED, CallPhase.ENDED)) {
            sink.posts.clear()
            store.clearUser("me")
            busyRingInAChatWithAnEarlierCall(
                earlier,
                listOf(io.wolftown.kaiku.data.ws.ServerEvent.CallEnded(ch2, callB, "no_answer")),
            )
            endPushOfBInANewProcess()
            assertEquals("$earlier: ${sink.posts}", 1, sink.posts.count { it.kind == CallKind.MISSED && it.callId == callB })
        }
    }

    /**
     * Call work queued while the key storage could be read may run in a process that cannot read
     * it: it waits, without reading, refreshing or clearing the stored session.
     */
    @Test
    fun `queued call work waits while the key storage cannot be read`() = kotlinx.coroutines.test.runTest {
        val untouchable: TokenStorage = mockk() // no answers: every access throws
        val refreshes: TokenRefresher = mockk()
        val gated = CallWakeProcessor(untouchable, refreshes, names, store, calls, keyStorage = { true })
        assertEquals(CallOutcome.DEFERRED, gated.process(ringing(), owner))
        assertEquals(CallOutcome.DEFERRED, gated.process(ended(CallEndReason.NO_ANSWER), owner))
        io.mockk.verify { untouchable wasNot io.mockk.Called }
        io.mockk.verify { refreshes wasNot io.mockk.Called }
        assertTrue(sink.posts.isEmpty())
    }
}
