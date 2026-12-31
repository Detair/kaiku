package io.wolftown.kaiku.data.ws

import app.cash.turbine.test
import io.mockk.every
import io.mockk.mockk
import io.mockk.verify
import io.wolftown.kaiku.data.auth.RefreshResult
import io.wolftown.kaiku.data.auth.TokenRefresher
import io.wolftown.kaiku.data.local.AuthSession
import io.wolftown.kaiku.data.local.AuthState
import io.wolftown.kaiku.data.local.TokenStorage
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharedFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceTimeBy
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
class RealtimeConnectionManagerTest {

    // -- Fakes ----------------------------------------------------------------

    private class FakeSocket(private val log: MutableList<String>) : RealtimeSocket {
        val state = MutableStateFlow(ConnectionState.Disconnected)
        override val connectionState: StateFlow<ConnectionState> = state

        private val _events = MutableSharedFlow<ServerEvent>(extraBufferCapacity = 64)
        override val events: SharedFlow<ServerEvent> = _events

        /** Access tokens of every connect that opened a socket. */
        val connects = mutableListOf<String>()
        var disconnects = 0
        val sent = mutableListOf<ClientEvent>()

        /**
         * When set, the next connect fails synchronously into this state. Collectors
         * only see the conflated value, so e.g. Disconnected -> Connecting -> Disconnected
         * is never observed (like OkHttp failing before the collector resumes).
         */
        var failNextConnectWith: ConnectionState? = null

        override fun connect(serverUrl: String, accessToken: String) {
            if (state.value == ConnectionState.Connecting || state.value == ConnectionState.Connected) return
            connects += accessToken
            log += "connect:$accessToken"
            state.value = ConnectionState.Connecting
            failNextConnectWith?.let {
                failNextConnectWith = null
                state.value = it
            }
        }

        override fun disconnect() {
            disconnects++
            log += "disconnect"
            state.value = ConnectionState.Disconnected
        }

        override fun send(event: ClientEvent): Boolean {
            sent += event
            return state.value == ConnectionState.Connected
        }

        fun ready() {
            state.value = ConnectionState.Connected
            _events.tryEmit(ServerEvent.Ready("user-1"))
        }

        fun pong() {
            _events.tryEmit(ServerEvent.Pong)
        }

        fun emit(event: ServerEvent) {
            _events.tryEmit(event)
        }

        /** Server or network closed the socket. */
        fun drop() {
            state.value = ConnectionState.Disconnected
        }

        /** Server closed with 1008. */
        fun rejectAuth() {
            state.value = ConnectionState.AuthRejected
        }
    }

    /** Token store backed by plain fields, with expiry on the test's virtual clock. */
    private class Tokens(private val now: () -> Long) {
        var accessToken: String? = "token-0"
        var expiresAt: Long = 15 * 60_000L
        var refreshToken: String? = "refresh-0"
        var generation = 0L
        private var rotations = 0

        /** One-shot hook run when the access token is read (e.g. by attemptConnect right before connecting). */
        var onAccessTokenRead: (() -> Unit)? = null

        val storage: TokenStorage = mockk(relaxed = true) {
            every { getAccessToken() } answers {
                onAccessTokenRead?.let { hook ->
                    onAccessTokenRead = null
                    hook()
                }
                accessToken
            }
            every { getRefreshToken() } answers { refreshToken }
            every { getSessionGeneration() } answers { generation }
            // Like TokenStorage: clears only if the refresh token still matches.
            every { clearIfRefreshTokenIs(any()) } answers {
                if (firstArg<String?>() == refreshToken) {
                    accessToken = null
                    refreshToken = null
                    generation++
                    true
                } else {
                    false
                }
            }
            every { getAccessTokenExpiresAtMillis() } answers { expiresAt }
            every { getServerUrl() } returns "https://kaiku.example.com"
        }

        fun rotate() {
            rotations++
            accessToken = "token-$rotations"
            expiresAt = now() + 15 * 60_000L
        }
    }

    /** Behaves like KaikuHttpClient: AUTH_REJECTED / NO_SESSION end the session. */
    private class FakeRefresher(
        private val tokens: Tokens,
        private val authState: AuthState,
        private val now: () -> Long,
        private val log: MutableList<String>,
    ) : TokenRefresher {
        var ensureResult = RefreshResult.SUCCESS
        /** When set, ensureFresh suspends until it completes (an actor busy in a refresh). */
        var ensureGate: kotlinx.coroutines.CompletableDeferred<Unit>? = null
        var forceResult = RefreshResult.SUCCESS
        var ensureCalls = 0
        override val refreshOwed = MutableStateFlow(false)
        var forceCalls = 0

        override suspend fun ensureFresh(minValidityMs: Long): RefreshResult {
            ensureCalls++
            log += "ensureFresh"
            ensureGate?.await()
            val result = ensureResult
            if (result == RefreshResult.SUCCESS && tokens.expiresAt - now() < minValidityMs) tokens.rotate()
            endSessionIfRejected(result)
            return result
        }

        override suspend fun forceRefresh(): RefreshResult {
            forceCalls++
            log += "forceRefresh"
            val result = forceResult
            if (result == RefreshResult.SUCCESS) tokens.rotate()
            endSessionIfRejected(result)
            return result
        }

        private fun endSessionIfRejected(result: RefreshResult) {
            if (result == RefreshResult.AUTH_REJECTED || result == RefreshResult.NO_SESSION) {
                tokens.accessToken = null
                authState.setLoggedOut()
            }
        }
    }

    private class FakeConnectivity : ConnectivitySignal {
        override val isConnected = MutableStateFlow(true)
        override val networkId = MutableStateFlow<Long?>(1L)
    }

    private class Harness(scope: TestScope) {
        val now: () -> Long = { scope.testScheduler.currentTime }
        val log = mutableListOf<String>()
        val socket = FakeSocket(log)
        val tokens = Tokens(now)
        val authState = AuthState(scope.backgroundScope)
        val refresher = FakeRefresher(tokens, authState, now, log)
        val connectivity = FakeConnectivity()
        /** Sessions ended through the ordinary sign-out. */
        val signedOut = mutableListOf<AuthSession.LoggedIn>()
        val manager = RealtimeConnectionManager(
            socket = socket,
            refresher = refresher,
            tokenStorage = tokens.storage,
            authState = authState,
            connectivity = connectivity,
            scope = scope.backgroundScope,
            clock = WallClock { scope.testScheduler.currentTime },
            backoff = ReconnectBackoff(jitter = 0.0),
            expiryClock = WallClock { scope.testScheduler.currentTime },
            signOut = { session ->
                signedOut += session
                authState.setLoggedOutIf(session.sessionId)
            },
        )
    }

    private fun runManagerTest(body: suspend TestScope.(Harness) -> Unit) =
        runTest(StandardTestDispatcher()) { body(Harness(this)) }

    /** Logs in, starts the manager and completes the handshake. */
    private fun TestScope.connected(h: Harness) {
        h.authState.setLoggedIn("user-1")
        h.manager.start()
        runCurrent()
        h.socket.ready()
        runCurrent()
        assertEquals(RealtimeStatus.Connected, h.manager.status.value)
    }

    private val fiveMinutes = 5 * 60_000L

    // -- Tests ----------------------------------------------------------------

    @Test
    fun `login with expired token refreshes before connecting`() = runManagerTest { h ->
        h.tokens.expiresAt = 0L // expired locally
        h.authState.setLoggedIn("user-1")
        h.manager.start()
        runCurrent()

        assertEquals(listOf("ensureFresh", "connect:token-1"), h.log.take(2))
        assertEquals(listOf("token-1"), h.socket.connects)
    }

    @Test
    fun `disconnect schedules reconnect with backoff`() = runManagerTest { h ->
        connected(h)

        h.socket.drop()
        runCurrent()
        assertEquals(RealtimeStatus.Reconnecting, h.manager.status.value)

        advanceTimeBy(999)
        assertEquals(1, h.socket.connects.size)

        advanceTimeBy(2)
        assertEquals(2, h.socket.connects.size)
        // Every attempt starts with ensureFresh.
        assertEquals("ensureFresh", h.log[h.log.lastIndexOf("connect:token-0") - 1])
    }

    @Test
    fun `auth rejected close forces refresh even when token not locally expired`() = runManagerTest { h ->
        h.authState.setLoggedIn("user-1")
        h.manager.start()
        runCurrent()
        assertEquals(listOf("token-0"), h.socket.connects)

        h.socket.rejectAuth()
        runCurrent()

        assertEquals(1, h.refresher.forceCalls)
        assertEquals(listOf("token-0", "token-1"), h.socket.connects)
    }

    @Test
    fun `auth rejected refresh logs out and stops reconnecting`() = runManagerTest { h ->
        h.refresher.forceResult = RefreshResult.AUTH_REJECTED
        h.authState.setLoggedIn("user-1")
        h.manager.start()
        runCurrent()

        h.socket.rejectAuth()
        runCurrent()
        advanceTimeBy(fiveMinutes)

        assertEquals(1, h.refresher.forceCalls)
        assertEquals(1, h.socket.connects.size)
        assertEquals(AuthSession.LoggedOut, h.authState.session.value)
        assertEquals(RealtimeStatus.Idle, h.manager.status.value)
    }

    @Test
    fun `repeated auth rejects after successful refresh log out`() = runManagerTest { h ->
        h.authState.setLoggedIn("user-1")
        h.manager.start()
        runCurrent()

        repeat(RealtimeConnectionManager.MAX_CONSECUTIVE_AUTH_REJECTS) {
            h.socket.rejectAuth()
            runCurrent()
        }

        assertEquals(AuthSession.LoggedOut, h.authState.session.value)
        // Through the ordinary sign-out, for exactly this session; the tokens are never cleared beside it.
        assertEquals(1, h.signedOut.size)
        verify(exactly = 0) { h.tokens.storage.clear() }
        assertEquals(RealtimeConnectionManager.MAX_CONSECUTIVE_AUTH_REJECTS - 1, h.refresher.forceCalls)
        val connectsAtLogout = h.socket.connects.size
        assertEquals(RealtimeConnectionManager.MAX_CONSECUTIVE_AUTH_REJECTS, connectsAtLogout)

        advanceTimeBy(fiveMinutes)
        assertEquals(connectsAtLogout, h.socket.connects.size)
        assertEquals(RealtimeStatus.Idle, h.manager.status.value)
    }

    @Test
    fun `missing pong triggers reconnect`() = runManagerTest { h ->
        connected(h)
        val disconnectsBefore = h.socket.disconnects

        advanceTimeBy(RealtimeConnectionManager.PONG_TIMEOUT_MS)
        assertEquals(disconnectsBefore, h.socket.disconnects)
        assertTrue(h.socket.sent.contains(ClientEvent.Ping))

        advanceTimeBy(2) // now > lastPongAt + PONG_TIMEOUT_MS
        assertEquals(disconnectsBefore + 1, h.socket.disconnects)
        assertEquals(RealtimeStatus.Reconnecting, h.manager.status.value)

        advanceTimeBy(1_001) // first backoff step
        assertEquals(2, h.socket.connects.size)
    }

    @Test
    fun `pong keeps connection alive`() = runManagerTest { h ->
        connected(h)
        val disconnectsBefore = h.socket.disconnects

        repeat((fiveMinutes / RealtimeConnectionManager.PING_INTERVAL_MS).toInt()) {
            advanceTimeBy(RealtimeConnectionManager.PING_INTERVAL_MS)
            h.socket.pong()
            runCurrent()
        }

        assertEquals(disconnectsBefore, h.socket.disconnects)
        assertEquals(1, h.socket.connects.size)
        assertEquals(RealtimeStatus.Connected, h.manager.status.value)
        assertTrue(h.socket.sent.count { it == ClientEvent.Ping } >= 9)
    }

    @Test
    fun `network loss pauses and regain reconnects immediately`() = runManagerTest { h ->
        connected(h)

        h.connectivity.isConnected.value = false
        runCurrent()
        assertEquals(RealtimeStatus.Offline, h.manager.status.value)

        advanceTimeBy(fiveMinutes)
        assertEquals(1, h.socket.connects.size)

        h.connectivity.isConnected.value = true
        runCurrent()
        assertEquals(2, h.socket.connects.size)
    }

    @Test
    fun `network change while connected forces reconnect`() = runManagerTest { h ->
        connected(h)
        val disconnectsBefore = h.socket.disconnects

        h.connectivity.networkId.value = 2L
        runCurrent()

        assertEquals(disconnectsBefore + 1, h.socket.disconnects)
        assertEquals(2, h.socket.connects.size)
    }

    @Test
    fun `app foreground reconnects without waiting for backoff`() = runManagerTest { h ->
        connected(h)
        h.socket.drop()
        runCurrent()
        assertEquals(RealtimeStatus.Reconnecting, h.manager.status.value)

        h.manager.onAppForeground()
        runCurrent()
        assertEquals(2, h.socket.connects.size)
        h.socket.ready()
        runCurrent()

        // The pending backoff retry was cancelled: no extra connect later.
        h.socket.pong()
        advanceTimeBy(RealtimeConnectionManager.PING_INTERVAL_MS)
        assertEquals(2, h.socket.connects.size)
        assertEquals(RealtimeStatus.Connected, h.manager.status.value)
    }

    @Test
    fun `foreground while connected pings and reconnects quickly without pong`() = runManagerTest { h ->
        connected(h)
        val pingsBefore = h.socket.sent.count { it == ClientEvent.Ping }
        val disconnectsBefore = h.socket.disconnects

        h.manager.onAppForeground()
        runCurrent()
        assertEquals(pingsBefore + 1, h.socket.sent.count { it == ClientEvent.Ping })

        advanceTimeBy(RealtimeConnectionManager.FOREGROUND_PONG_TIMEOUT_MS - 1)
        assertEquals(disconnectsBefore, h.socket.disconnects)
        assertEquals(RealtimeStatus.Connected, h.manager.status.value)

        advanceTimeBy(2)
        runCurrent()
        assertEquals(disconnectsBefore + 1, h.socket.disconnects)
        assertEquals(RealtimeStatus.Reconnecting, h.manager.status.value)
    }

    @Test
    fun `a dead socket reported by the voice call is dropped and reconnected at once`() = runManagerTest { h ->
        connected(h)
        val disconnectsBefore = h.socket.disconnects

        h.manager.reportDeadSocket()
        runCurrent()

        assertEquals(disconnectsBefore + 1, h.socket.disconnects)
        assertEquals(RealtimeStatus.Reconnecting, h.manager.status.value)
    }

    @Test
    fun `foreground probe answered by pong keeps the connection`() = runManagerTest { h ->
        connected(h)
        val disconnectsBefore = h.socket.disconnects

        h.manager.onAppForeground()
        runCurrent()
        h.socket.pong()
        runCurrent()
        advanceTimeBy(RealtimeConnectionManager.FOREGROUND_PONG_TIMEOUT_MS + 1)
        runCurrent()

        assertEquals(disconnectsBefore, h.socket.disconnects)
        assertEquals(1, h.socket.connects.size)
        assertEquals(RealtimeStatus.Connected, h.manager.status.value)
    }

    @Test
    fun `connect without Ready times out and reconnects`() = runManagerTest { h ->
        h.authState.setLoggedIn("user-1")
        h.manager.start()
        runCurrent()
        assertEquals(1, h.socket.connects.size)
        val disconnectsBefore = h.socket.disconnects

        advanceTimeBy(RealtimeConnectionManager.CONNECT_TIMEOUT_MS)
        assertEquals(disconnectsBefore, h.socket.disconnects)

        advanceTimeBy(2) // past CONNECT_TIMEOUT_MS
        assertEquals(disconnectsBefore + 1, h.socket.disconnects)
        assertEquals(RealtimeStatus.Reconnecting, h.manager.status.value)

        advanceTimeBy(1_001) // first backoff step
        assertEquals(2, h.socket.connects.size)

        // Ready on the new socket clears its timeout.
        h.socket.ready()
        runCurrent()
        h.socket.pong()
        advanceTimeBy(RealtimeConnectionManager.CONNECT_TIMEOUT_MS + 1)
        assertEquals(disconnectsBefore + 1, h.socket.disconnects)
        assertEquals(RealtimeStatus.Connected, h.manager.status.value)
    }

    @Test
    fun `foreground recovers when socket already disconnected unobserved`() = runManagerTest { h ->
        // The first connect fails before the collector sees Connecting, so the
        // manager never observes the Disconnected and still reports Connecting.
        h.manager.start()
        runCurrent() // drain the initial inputs so no queued socket state can reveal the failure
        h.socket.failNextConnectWith = ConnectionState.Disconnected
        h.authState.setLoggedIn("user-1")
        runCurrent()
        assertEquals(1, h.socket.connects.size)
        assertEquals(ConnectionState.Disconnected, h.socket.state.value)
        assertEquals(RealtimeStatus.Connecting, h.manager.status.value)

        h.manager.onAppForeground()
        runCurrent()

        assertEquals(2, h.socket.connects.size)
        assertEquals(ConnectionState.Connecting, h.socket.state.value)
    }

    @Test
    fun `unobserved disconnect is recovered by connect timeout`() = runManagerTest { h ->
        h.manager.start()
        runCurrent() // drain the initial inputs so no queued socket state can reveal the failure
        h.socket.failNextConnectWith = ConnectionState.Disconnected
        h.authState.setLoggedIn("user-1")
        runCurrent()
        assertEquals(1, h.socket.connects.size)

        advanceTimeBy(RealtimeConnectionManager.CONNECT_TIMEOUT_MS + 1 + 1_001)
        assertEquals(2, h.socket.connects.size)
    }

    @Test
    fun `logout disconnects socket`() = runManagerTest { h ->
        connected(h)
        val disconnectsBefore = h.socket.disconnects

        h.authState.setLoggedOut()
        runCurrent()

        assertEquals(disconnectsBefore + 1, h.socket.disconnects)
        assertEquals(RealtimeStatus.Idle, h.manager.status.value)

        advanceTimeBy(fiveMinutes)
        assertEquals(1, h.socket.connects.size)
    }

    @Test
    fun `status reflects reconnecting then connected`() = runManagerTest { h ->
        h.manager.start()
        runCurrent()

        h.manager.status.test {
            assertEquals(RealtimeStatus.Idle, awaitItem())

            h.authState.setLoggedIn("user-1")
            runCurrent()
            assertEquals(RealtimeStatus.Connecting, awaitItem())

            h.socket.ready()
            runCurrent()
            assertEquals(RealtimeStatus.Connected, awaitItem())

            h.socket.drop()
            runCurrent()
            assertEquals(RealtimeStatus.Reconnecting, awaitItem())

            advanceTimeBy(1_001)
            assertEquals(2, h.socket.connects.size)
            h.socket.ready()
            runCurrent()
            assertEquals(RealtimeStatus.Connected, awaitItem())

            cancelAndIgnoreRemainingEvents()
        }
    }

    // -- C4: pending password change -------------------------------------------

    @Test
    fun `password change required error logs out and never reconnects`() = runManagerTest { h ->
        connected(h)

        // Frame auth refusal: error event first, then close 1008.
        h.socket.emit(ServerEvent.Error("PASSWORD_CHANGE_REQUIRED", "server text"))
        runCurrent()

        assertEquals(AuthSession.LoggedOut, h.authState.session.value)
        assertEquals(RealtimeStatus.Idle, h.manager.status.value)
        verify { h.tokens.storage.clearIfRefreshTokenIs("refresh-0") }
        verify(exactly = 0) { h.tokens.storage.clear() }

        h.socket.rejectAuth()
        runCurrent()
        advanceTimeBy(10 * fiveMinutes)
        runCurrent()

        assertEquals(1, h.socket.connects.size)
        assertEquals(0, h.refresher.forceCalls)
        assertEquals(RealtimeStatus.Idle, h.manager.status.value)
    }

    @Test
    fun `lowercase password change required error logs out`() = runManagerTest { h ->
        connected(h)

        h.socket.emit(ServerEvent.Error("password_change_required", "server text"))
        runCurrent()

        assertEquals(AuthSession.LoggedOut, h.authState.session.value)
        assertEquals(RealtimeStatus.Idle, h.manager.status.value)
    }

    @Test
    fun `stale password change refusal keeps a newer login`() = runManagerTest { h ->
        connected(h)
        // A newer login landed (new generation and tokens) before the refusal is handled.
        h.tokens.generation = 5L
        h.tokens.refreshToken = "refresh-new"

        h.socket.emit(ServerEvent.Error("PASSWORD_CHANGE_REQUIRED", "server text"))
        runCurrent()

        assertTrue(h.authState.session.value is AuthSession.LoggedIn)
        assertEquals("refresh-new", h.tokens.refreshToken)
        verify(exactly = 0) { h.tokens.storage.clearIfRefreshTokenIs(any()) }
        verify(exactly = 0) { h.tokens.storage.clear() }
    }

    @Test
    fun `other server errors keep the session`() = runManagerTest { h ->
        connected(h)

        h.socket.emit(ServerEvent.Error("RATE_LIMITED", "server text"))
        runCurrent()

        assertTrue(h.authState.session.value is AuthSession.LoggedIn)
        assertEquals(RealtimeStatus.Connected, h.manager.status.value)
        verify(exactly = 0) { h.tokens.storage.clear() }
    }

    // -- Session teardown (Task 19) ------------------------------------------

    @Test
    fun `close for logout disconnects and stays closed while the session lasts`() = runManagerTest { h ->
        connected(h)
        val connectsBefore = h.socket.connects.size

        val sessionId = (h.authState.session.value as AuthSession.LoggedIn).sessionId
        val closing = backgroundScope.launch { h.manager.closeForLogout(sessionId) }
        runCurrent()

        assertTrue(closing.isCompleted)
        assertTrue(h.socket.disconnects >= 1)
        assertEquals(ConnectionState.Disconnected, h.socket.state.value)
        assertEquals(RealtimeStatus.Idle, h.manager.status.value)

        // Still LoggedIn until the logout finishes: nothing may reconnect or refresh.
        h.manager.onAppForeground()
        h.connectivity.isConnected.value = false
        runCurrent()
        h.connectivity.isConnected.value = true
        runCurrent()
        advanceTimeBy(fiveMinutes)
        assertEquals(connectsBefore, h.socket.connects.size)

        // A new login connects again.
        h.authState.setLoggedOut()
        runCurrent()
        h.authState.setLoggedIn("user-1")
        runCurrent()
        assertEquals(connectsBefore + 1, h.socket.connects.size)
    }

    @Test
    fun `close for logout leaves a newer session alone`() = runManagerTest { h ->
        connected(h)
        val ended = (h.authState.session.value as AuthSession.LoggedIn).sessionId
        h.authState.setLoggedOut()
        h.authState.setLoggedIn("user-2") // a newer login before the old session's teardown step
        runCurrent()
        h.socket.ready()
        runCurrent()
        val disconnectsBefore = h.socket.disconnects

        val closing = backgroundScope.launch { h.manager.closeForLogout(ended) }
        runCurrent()

        assertTrue(closing.isCompleted)
        assertEquals(disconnectsBefore, h.socket.disconnects)
        assertEquals(RealtimeStatus.Connected, h.manager.status.value)
    }

    @Test
    fun `close for logout closes the socket even while the actor is busy`() = runManagerTest { h ->
        // Proactive refresh due 10 s after connecting (expiry 70 s, lead 60 s),
        // well before the pong watchdog.
        h.tokens.expiresAt = 70_000L
        connected(h)
        val sessionId = (h.authState.session.value as AuthSession.LoggedIn).sessionId
        val connectsBefore = h.socket.connects.size
        // The proactive refresh hangs: the actor is stuck in ensureFresh, socket still open.
        val gate = kotlinx.coroutines.CompletableDeferred<Unit>()
        h.refresher.ensureGate = gate
        advanceTimeBy(RealtimeConnectionManager.MIN_REFRESH_DELAY_MS + 1)
        assertTrue(h.log.count { it == "ensureFresh" } >= 2) // the refresh is in progress
        assertEquals(RealtimeStatus.Connected, h.manager.status.value)

        val closing = backgroundScope.launch { h.manager.closeForLogout(sessionId) }
        runCurrent()

        // Closed at once, although the actor has not handled the request yet.
        assertEquals(1, h.socket.disconnects)
        assertTrue(!closing.isCompleted)

        gate.complete(Unit)
        runCurrent()
        assertTrue(closing.isCompleted)
        advanceTimeBy(fiveMinutes)
        assertEquals(connectsBefore, h.socket.connects.size) // no reconnect for the closed session
    }

    @Test
    fun `a refresh without an answer is repeated while the server still repeats it`() = runManagerTest { h ->
        h.tokens.expiresAt = 70_000L
        connected(h)
        h.refresher.ensureResult = RefreshResult.NETWORK_ERROR
        advanceTimeBy(RealtimeConnectionManager.MIN_REFRESH_DELAY_MS + 1)
        val afterFirst = h.refresher.ensureCalls

        advanceTimeBy(30_000)
        assertTrue("retries in 30 s: ${h.refresher.ensureCalls - afterFirst}", h.refresher.ensureCalls - afterFirst >= 5)
    }

    @Test
    fun `a refresh another request left unanswered is repeated long before the expiry`() = runManagerTest { h ->
        connected(h)
        val before = h.refresher.ensureCalls
        h.refresher.ensureResult = RefreshResult.NETWORK_ERROR

        h.refresher.refreshOwed.value = true
        advanceTimeBy(30_000)

        assertTrue("retries in 30 s: ${h.refresher.ensureCalls - before}", h.refresher.ensureCalls - before >= 5)
    }

    @Test
    fun `socket opened while the close runs is closed too`() = runManagerTest { h ->
        h.authState.setLoggedIn("user-1")
        val sessionId = (h.authState.session.value as AuthSession.LoggedIn).sessionId
        var closing: kotlinx.coroutines.Job? = null
        // The actor is past its last session check and reads the token; the
        // teardown's direct close runs now and finds no socket yet.
        h.tokens.onAccessTokenRead = {
            closing = backgroundScope.launch(start = kotlinx.coroutines.CoroutineStart.UNDISPATCHED) {
                h.manager.closeForLogout(sessionId)
            }
        }
        h.manager.start()
        runCurrent()

        assertEquals(1, h.socket.connects.size) // the actor did open a socket after the close
        assertTrue(closing?.isCompleted == true)
        assertEquals(ConnectionState.Disconnected, h.socket.state.value)
        advanceTimeBy(fiveMinutes)
        assertEquals(1, h.socket.connects.size)
    }
}
