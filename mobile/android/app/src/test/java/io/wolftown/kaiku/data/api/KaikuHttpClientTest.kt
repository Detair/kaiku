package io.wolftown.kaiku.data.api

import io.wolftown.kaiku.testutil.saveTokens
import io.ktor.client.engine.mock.*
import io.ktor.client.request.*
import io.ktor.client.statement.*
import io.ktor.http.*
import io.mockk.*
import io.wolftown.kaiku.data.KaikuJson
import io.wolftown.kaiku.data.auth.RefreshResult
import io.wolftown.kaiku.data.local.AuthState
import io.wolftown.kaiku.data.local.TokenStorage
import io.wolftown.kaiku.testutil.InMemorySharedPreferences
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.async
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.runTest
import kotlinx.serialization.json.jsonObject
import kotlinx.serialization.json.jsonPrimitive
import java.io.IOException
import java.util.concurrent.atomic.AtomicInteger
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test

class KaikuHttpClientTest {

    private lateinit var tokenStorage: TokenStorage
    private lateinit var authState: AuthState

    @Before
    fun setUp() {
        tokenStorage = mockk(relaxed = true)
        authState = mockk(relaxed = true)
        every { tokenStorage.getServerUrl() } returns "https://kaiku.example.com"
        // Conditional writers: relaxed mocks would return false (= "session changed").
        every { tokenStorage.clearIfRefreshTokenIs(any()) } returns true
        every {
            tokenStorage.saveTokensIfRefreshTokenIs(any(), any(), any(), any(), any())
        } returns true
    }

    private fun createClient(mockEngine: MockEngine): KaikuHttpClient {
        return KaikuHttpClient.forTesting(tokenStorage, authState, mockEngine)
    }

    // ========================================================================
    // Bearer token included when available
    // ========================================================================

    @Test
    fun `requests include Bearer token when token is available`() = runTest {
        every { tokenStorage.getAccessToken() } returns "test-access-token"

        val mockEngine = MockEngine { request ->
            assertEquals(
                "Bearer test-access-token",
                request.headers[HttpHeaders.Authorization]
            )
            respond(
                content = """{"status": "ok"}""",
                status = HttpStatusCode.OK,
                headers = headersOf(HttpHeaders.ContentType, "application/json")
            )
        }

        val client = createClient(mockEngine)

        val response = client.activeClient().get("/api/test")
        assertEquals(HttpStatusCode.OK, response.status)
    }

    // ========================================================================
    // No Authorization header when no token
    // ========================================================================

    @Test
    fun `requests omit Authorization header when no token`() = runTest {
        every { tokenStorage.getAccessToken() } returns null

        val mockEngine = MockEngine { request ->
            assertNull(
                "Authorization header should not be present",
                request.headers[HttpHeaders.Authorization]
            )
            respond(
                content = """{"status": "ok"}""",
                status = HttpStatusCode.OK,
                headers = headersOf(HttpHeaders.ContentType, "application/json")
            )
        }

        val client = createClient(mockEngine)

        val response = client.activeClient().get("/api/test")
        assertEquals(HttpStatusCode.OK, response.status)
    }

    // ========================================================================
    // 401 triggers refresh and retries with new token
    // ========================================================================

    @Test
    fun `on 401 triggers token refresh and retries with new token`() = runTest {
        var requestCount = 0
        // Simulate mutable token state
        var currentAccessToken: String? = "expired-token"

        every { tokenStorage.getAccessToken() } answers { currentAccessToken }
        every { tokenStorage.getRefreshToken() } returns "valid-refresh-token"
        every { tokenStorage.getUserId() } returns "user-123"
        every {
            tokenStorage.saveTokensIfRefreshTokenIs(any(), any(), any(), any(), any())
        } answers {
            currentAccessToken = secondArg()
            true
        }

        val mockEngine = MockEngine { request ->
            requestCount++
            when {
                // Refresh request
                request.url.encodedPath == "/auth/refresh" -> {
                    respond(
                        content = """{
                            "access_token": "new-access-token",
                            "refresh_token": "new-refresh-token",
                            "expires_in": 900,
                            "token_type": "Bearer",
                            "setup_required": false
                        }""",
                        status = HttpStatusCode.OK,
                        headers = headersOf(HttpHeaders.ContentType, "application/json")
                    )
                }
                // First request to /api/test -> 401
                requestCount == 1 -> {
                    respond(
                        content = """{"error": "unauthorized"}""",
                        status = HttpStatusCode.Unauthorized,
                        headers = headersOf(HttpHeaders.ContentType, "application/json")
                    )
                }
                // Retry request to /api/test -> 200
                else -> {
                    assertEquals(
                        "Bearer new-access-token",
                        request.headers[HttpHeaders.Authorization]
                    )
                    respond(
                        content = """{"status": "ok"}""",
                        status = HttpStatusCode.OK,
                        headers = headersOf(HttpHeaders.ContentType, "application/json")
                    )
                }
            }
        }

        val client = createClient(mockEngine)

        val response = client.activeClient().get("/api/test")
        assertEquals(HttpStatusCode.OK, response.status)

        // Verify tokens were saved
        verify {
            tokenStorage.saveTokensIfRefreshTokenIs(
                expectedRefreshToken = "valid-refresh-token",
                accessToken = "new-access-token",
                refreshToken = "new-refresh-token",
                expiresIn = 900,
                userId = "user-123"
            )
        }
    }

    // ========================================================================
    // Refresh failure (401) triggers logout
    // ========================================================================

    @Test
    fun `on refresh failure 401 calls authState setLoggedOut`() = runTest {
        every { tokenStorage.getAccessToken() } returns "expired-token"
        every { tokenStorage.getRefreshToken() } returns "invalid-refresh-token"

        val mockEngine = MockEngine { request ->
            when {
                request.url.encodedPath == "/auth/refresh" -> {
                    respond(
                        content = """{"error": "invalid refresh token"}""",
                        status = HttpStatusCode.Unauthorized,
                        headers = headersOf(HttpHeaders.ContentType, "application/json")
                    )
                }
                else -> {
                    respond(
                        content = """{"error": "unauthorized"}""",
                        status = HttpStatusCode.Unauthorized,
                        headers = headersOf(HttpHeaders.ContentType, "application/json")
                    )
                }
            }
        }

        val client = createClient(mockEngine)

        val response = client.activeClient().get("/api/test")
        assertEquals(HttpStatusCode.Unauthorized, response.status)

        verify { authState.setLoggedOut() }
    }

    // ========================================================================
    // Refresh failure (403) triggers logout
    // ========================================================================

    @Test
    fun `on refresh failure 403 calls authState setLoggedOut`() = runTest {
        every { tokenStorage.getAccessToken() } returns "expired-token"
        every { tokenStorage.getRefreshToken() } returns "revoked-refresh-token"

        val mockEngine = MockEngine { request ->
            when {
                request.url.encodedPath == "/auth/refresh" -> {
                    respond(
                        content = """{"error": "forbidden"}""",
                        status = HttpStatusCode.Forbidden,
                        headers = headersOf(HttpHeaders.ContentType, "application/json")
                    )
                }
                else -> {
                    respond(
                        content = """{"error": "unauthorized"}""",
                        status = HttpStatusCode.Unauthorized,
                        headers = headersOf(HttpHeaders.ContentType, "application/json")
                    )
                }
            }
        }

        val client = createClient(mockEngine)

        val response = client.activeClient().get("/api/test")
        assertEquals(HttpStatusCode.Unauthorized, response.status)

        verify { authState.setLoggedOut() }
    }

    // ========================================================================
    // No refresh token available -- skip refresh, propagate 401
    // ========================================================================

    @Test
    fun `on 401 without refresh token skips refresh and propagates 401`() = runTest {
        every { tokenStorage.getAccessToken() } returns "expired-token"
        every { tokenStorage.getRefreshToken() } returns null

        val mockEngine = MockEngine {
            respond(
                content = """{"error": "unauthorized"}""",
                status = HttpStatusCode.Unauthorized,
                headers = headersOf(HttpHeaders.ContentType, "application/json")
            )
        }

        val client = createClient(mockEngine)

        val response = client.activeClient().get("/api/test")
        assertEquals(HttpStatusCode.Unauthorized, response.status)

        // Should still logout since we got a 401 with no refresh token
        verify { authState.setLoggedOut() }
        verify { tokenStorage.clearIfRefreshTokenIs(null) }
    }

    // ========================================================================
    // Concurrent requests share single refresh (mutex)
    // ========================================================================

    @Test
    fun `concurrent requests during refresh do not trigger multiple refresh calls`() = runTest {
        var refreshCallCount = 0
        // Simulate mutable token state: saveTokens updates the returned value
        var currentAccessToken = "expired-token"

        every { tokenStorage.getAccessToken() } answers { currentAccessToken }
        every { tokenStorage.getRefreshToken() } returns "valid-refresh-token"
        every { tokenStorage.getUserId() } returns "user-123"
        every {
            tokenStorage.saveTokensIfRefreshTokenIs(any(), any(), any(), any(), any())
        } answers {
            // Simulate real token storage: update the current token
            currentAccessToken = secondArg()
            true
        }

        val mockEngine = MockEngine { request ->
            when {
                request.url.encodedPath == "/auth/refresh" -> {
                    refreshCallCount++
                    respond(
                        content = """{
                            "access_token": "new-access-token",
                            "refresh_token": "new-refresh-token",
                            "expires_in": 900,
                            "token_type": "Bearer",
                            "setup_required": false
                        }""",
                        status = HttpStatusCode.OK,
                        headers = headersOf(HttpHeaders.ContentType, "application/json")
                    )
                }
                else -> {
                    if (request.headers[HttpHeaders.Authorization] == "Bearer expired-token") {
                        respond(
                            content = """{"error": "unauthorized"}""",
                            status = HttpStatusCode.Unauthorized,
                            headers = headersOf(HttpHeaders.ContentType, "application/json")
                        )
                    } else {
                        respond(
                            content = """{"status": "ok"}""",
                            status = HttpStatusCode.OK,
                            headers = headersOf(HttpHeaders.ContentType, "application/json")
                        )
                    }
                }
            }
        }

        val client = createClient(mockEngine)

        // Launch two sequential requests that both start with expired token.
        // The first triggers a refresh; the second should detect the token
        // was already refreshed (via the mutex double-check) and skip refresh.
        val response1 = client.activeClient().get("/api/test1")
        val response2 = client.activeClient().get("/api/test2")

        assertEquals(HttpStatusCode.OK, response1.status)
        assertEquals(HttpStatusCode.OK, response2.status)

        // Only the first request should have triggered a refresh
        assertEquals(
            "Only one refresh call should be made",
            1,
            refreshCallCount
        )
    }

    // ========================================================================
    // Base URL is set from server URL
    // ========================================================================

    @Test
    fun `base URL is set from tokenStorage serverUrl`() = runTest {
        every { tokenStorage.getAccessToken() } returns null
        every { tokenStorage.getServerUrl() } returns "https://my-server.example.com"

        val mockEngine = MockEngine { request ->
            assertEquals("my-server.example.com", request.url.host)
            assertEquals("https", request.url.protocol.name)
            respond(
                content = """{"status": "ok"}""",
                status = HttpStatusCode.OK,
                headers = headersOf(HttpHeaders.ContentType, "application/json")
            )
        }

        val client = createClient(mockEngine)

        val response = client.activeClient().get("/api/test")
        assertEquals(HttpStatusCode.OK, response.status)
    }

    // ========================================================================
    // Content-Type default is application/json
    // ========================================================================

    @Test
    fun `default content type is application json`() = runTest {
        every { tokenStorage.getAccessToken() } returns null

        val mockEngine = MockEngine { request ->
            val contentTypeHeader = request.headers[HttpHeaders.ContentType]
            assertEquals(
                "application/json",
                contentTypeHeader
            )
            respond(
                content = """{"status": "ok"}""",
                status = HttpStatusCode.OK,
                headers = headersOf(HttpHeaders.ContentType, "application/json")
            )
        }

        val client = createClient(mockEngine)

        val response = client.activeClient().get("/api/test")
        assertEquals(HttpStatusCode.OK, response.status)
    }

    // ========================================================================
    // TokenRefresher: refresh goes through the configured pipeline
    // ========================================================================

    private fun MockRequestHandleScope.refreshOk(accessToken: String = "new-access-token") = respond(
        content = """{
            "access_token": "$accessToken",
            "refresh_token": "new-refresh-token",
            "expires_in": 900,
            "token_type": "Bearer",
            "setup_required": false
        }""",
        status = HttpStatusCode.OK,
        headers = headersOf(HttpHeaders.ContentType, "application/json")
    )

    /** Mutable token state backing the relaxed TokenStorage mock. */
    private fun stubTokenState(initialAccessToken: String, expiresAtMillis: Long) {
        var currentAccessToken: String? = initialAccessToken
        every { tokenStorage.getAccessToken() } answers { currentAccessToken }
        every { tokenStorage.getAccessTokenExpiresAtMillis() } returns expiresAtMillis
        every { tokenStorage.getRefreshToken() } returns "valid-refresh-token"
        every { tokenStorage.getUserId() } returns "user-123"
        every {
            tokenStorage.saveTokensIfRefreshTokenIs(any(), any(), any(), any(), any())
        } answers {
            currentAccessToken = secondArg()
            true
        }
    }

    @Test
    fun `refresh request is sent to configured server host`() = runTest {
        stubTokenState("expired-token", expiresAtMillis = 0L)
        var refreshRequests = 0

        val mockEngine = MockEngine { request ->
            refreshRequests++
            assertEquals(URLProtocol.HTTPS, request.url.protocol)
            assertEquals("kaiku.example.com", request.url.host)
            assertEquals("/auth/refresh", request.url.encodedPath)
            assertEquals(HttpMethod.Post, request.method)
            assertNull(
                "Refresh request must not carry the access token",
                request.headers[HttpHeaders.Authorization]
            )
            val body = KaikuJson.parseToJsonElement(
                request.body.toByteArray().decodeToString()
            ).jsonObject
            assertEquals("valid-refresh-token", body["refresh_token"]?.jsonPrimitive?.content)
            refreshOk()
        }

        val client = createClient(mockEngine)

        assertEquals(RefreshResult.SUCCESS, client.forceRefresh())
        assertEquals(1, refreshRequests)
    }

    @Test
    fun `ensureFresh skips network when token valid long enough`() = runTest {
        stubTokenState("valid-token", expiresAtMillis = System.currentTimeMillis() + 10 * 60_000L)
        var requestCount = 0

        val mockEngine = MockEngine {
            requestCount++
            refreshOk()
        }

        val client = createClient(mockEngine)

        assertEquals(RefreshResult.SUCCESS, client.ensureFresh())
        assertEquals(0, requestCount)
        verify(exactly = 0) {
            tokenStorage.saveTokensIfRefreshTokenIs(any(), any(), any(), any(), any())
        }
    }

    @Test
    fun `ensureFresh refreshes when token expires within lead time`() = runTest {
        stubTokenState("almost-expired-token", expiresAtMillis = System.currentTimeMillis() + 30_000L)
        var refreshRequests = 0

        val mockEngine = MockEngine { request ->
            assertEquals("/auth/refresh", request.url.encodedPath)
            refreshRequests++
            refreshOk()
        }

        val client = createClient(mockEngine)

        assertEquals(RefreshResult.SUCCESS, client.ensureFresh(minValidityMs = 60_000))
        assertEquals(1, refreshRequests)
        verify {
            tokenStorage.saveTokensIfRefreshTokenIs(
                expectedRefreshToken = "valid-refresh-token",
                accessToken = "new-access-token",
                refreshToken = "new-refresh-token",
                expiresIn = 900,
                userId = "user-123"
            )
        }
    }

    @Test
    fun `forceRefresh with rejected refresh token logs out`() = runTest {
        stubTokenState("expired-token", expiresAtMillis = 0L)

        val mockEngine = MockEngine {
            respond(
                content = """{"error": "invalid refresh token"}""",
                status = HttpStatusCode.Unauthorized,
                headers = headersOf(HttpHeaders.ContentType, "application/json")
            )
        }

        val client = createClient(mockEngine)

        assertEquals(RefreshResult.AUTH_REJECTED, client.forceRefresh())
        verify { authState.setLoggedOut() }
        verify { tokenStorage.clearIfRefreshTokenIs("valid-refresh-token") }
    }

    @Test
    fun `forceRefresh network failure keeps session`() = runTest {
        stubTokenState("expired-token", expiresAtMillis = 0L)

        val mockEngine = MockEngine { throw IOException("network unreachable") }

        val client = createClient(mockEngine)

        assertEquals(RefreshResult.NETWORK_ERROR, client.forceRefresh())
        verify(exactly = 0) { authState.setLoggedOut() }
        verify(exactly = 0) { tokenStorage.clearIfRefreshTokenIs(any()) }
    }

    @Test
    fun `concurrent 401s trigger a single refresh`() = runTest {
        stubTokenState("expired-token", expiresAtMillis = 0L)
        val refreshRequests = AtomicInteger(0)
        val expiredArrivals = AtomicInteger(0)
        val bothSentWithExpiredToken = CompletableDeferred<Unit>()

        val mockEngine = MockEngine { request ->
            when {
                request.url.encodedPath == "/auth/refresh" -> {
                    refreshRequests.incrementAndGet()
                    refreshOk()
                }
                request.headers[HttpHeaders.Authorization] == "Bearer expired-token" -> {
                    // Hold both 401s until both requests were sent with the old token,
                    // so they genuinely race for the refresh.
                    if (expiredArrivals.incrementAndGet() == 2) {
                        bothSentWithExpiredToken.complete(Unit)
                    }
                    bothSentWithExpiredToken.await()
                    respond(
                        content = """{"error": "unauthorized"}""",
                        status = HttpStatusCode.Unauthorized,
                        headers = headersOf(HttpHeaders.ContentType, "application/json")
                    )
                }
                else -> {
                    assertEquals(
                        "Bearer new-access-token",
                        request.headers[HttpHeaders.Authorization]
                    )
                    respond(
                        content = """{"status": "ok"}""",
                        status = HttpStatusCode.OK,
                        headers = headersOf(HttpHeaders.ContentType, "application/json")
                    )
                }
            }
        }

        val client = createClient(mockEngine)

        val first = async { client.activeClient().get("/api/test1") }
        val second = async { client.activeClient().get("/api/test2") }

        assertEquals(HttpStatusCode.OK, first.await().status)
        assertEquals(HttpStatusCode.OK, second.await().status)
        assertEquals("Exactly one refresh request", 1, refreshRequests.get())
    }

    @Test
    fun `forceRefresh server error keeps session`() = runTest {
        stubTokenState("expired-token", expiresAtMillis = 0L)

        val mockEngine = MockEngine {
            respond(
                content = """{"error": "internal"}""",
                status = HttpStatusCode.ServiceUnavailable,
                headers = headersOf(HttpHeaders.ContentType, "application/json")
            )
        }

        val client = createClient(mockEngine)

        assertEquals(RefreshResult.NETWORK_ERROR, client.forceRefresh())
        verify(exactly = 0) { authState.setLoggedOut() }
        verify(exactly = 0) { tokenStorage.clearIfRefreshTokenIs(any()) }
        verify(exactly = 0) {
            tokenStorage.saveTokensIfRefreshTokenIs(any(), any(), any(), any(), any())
        }
    }

    @Test
    fun `forceRefresh with malformed request 400 keeps session`() = runTest {
        stubTokenState("expired-token", expiresAtMillis = 0L)

        val mockEngine = MockEngine {
            respond(
                content = """{"error": "bad request"}""",
                status = HttpStatusCode.BadRequest,
                headers = headersOf(HttpHeaders.ContentType, "application/json")
            )
        }

        val client = createClient(mockEngine)

        assertEquals(RefreshResult.NETWORK_ERROR, client.forceRefresh())
        verify(exactly = 0) { authState.setLoggedOut() }
        verify(exactly = 0) { tokenStorage.clearIfRefreshTokenIs(any()) }
    }

    // ========================================================================
    // Session races, against the real TokenStorage (in-memory preferences)
    // ========================================================================

    private fun realStorage(): TokenStorage =
        TokenStorage(InMemorySharedPreferences()).apply {
            saveServerUrl("https://kaiku.example.com")
            saveTokens(
                accessToken = "expired-token",
                refreshToken = "valid-refresh-token",
                expiresIn = 0,
                userId = "user-123"
            )
        }

    private fun MockRequestHandleScope.unauthorized() = respond(
        content = """{"error": "unauthorized"}""",
        status = HttpStatusCode.Unauthorized,
        headers = headersOf(HttpHeaders.ContentType, "application/json")
    )

    @Test
    fun `logout during in-flight refresh does not resurrect session`() = runTest {
        val storage = realStorage()

        val mockEngine = MockEngine {
            // User logs out while the refresh request is in flight
            storage.clear()
            refreshOk()
        }

        val client = KaikuHttpClient.forTesting(storage, authState, mockEngine)

        assertEquals(RefreshResult.NO_SESSION, client.forceRefresh())
        assertNull(storage.getAccessToken())
        assertNull(storage.getRefreshToken())
    }

    @Test
    fun `a lost refresh answer is asked for again at once with the same token`() = runTest {
        val storage = realStorage()
        val before = storage.getRefreshToken()
        val sent = mutableListOf<String>()

        val mockEngine = MockEngine { request ->
            sent += String(request.body.toByteArray())
            if (sent.size == 1) throw IOException("connection reset") else refreshOk()
        }

        val client = KaikuHttpClient.forTesting(storage, authState, mockEngine)

        assertEquals(RefreshResult.SUCCESS, client.forceRefresh())
        assertEquals(2, sent.size)
        assertEquals(sent[0], sent[1])
        assertNotEquals(before, storage.getRefreshToken())
        verify(exactly = 0) { authState.setLoggedOut() }
    }

    @Test
    fun `an unanswered refresh is owed although the access token is still valid`() = runTest {
        val storage = realStorage()
        storage.saveTokens("valid-token", "valid-refresh-token", 900, "user-123")
        var online = false
        var calls = 0

        val mockEngine = MockEngine {
            calls++
            if (online) refreshOk() else throw IOException("connection reset")
        }

        val client = KaikuHttpClient.forTesting(storage, authState, mockEngine)

        assertEquals(RefreshResult.NETWORK_ERROR, client.forceRefresh())
        assertTrue(client.refreshOwed.value)
        online = true
        assertEquals(RefreshResult.SUCCESS, client.ensureFresh())
        assertEquals(3, calls)
        assertFalse(client.refreshOwed.value)
        assertEquals(RefreshResult.SUCCESS, client.ensureFresh())
        assertEquals(3, calls)
    }

    @Test
    fun `a refresh is stored although its caller went away`() = runTest {
        val storage = realStorage()
        val before = storage.getRefreshToken()
        val arrived = CompletableDeferred<Unit>()
        val answer = CompletableDeferred<Unit>()

        val mockEngine = MockEngine {
            arrived.complete(Unit)
            answer.await()
            refreshOk()
        }

        val client = KaikuHttpClient.forTesting(storage, authState, mockEngine)
        val caller = launch { client.forceRefresh() }
        arrived.await()
        caller.cancel()
        answer.complete(Unit)
        caller.join()

        assertNotEquals(before, storage.getRefreshToken())
    }

    @Test
    fun `new login during in-flight refresh is not clobbered`() = runTest {
        val storage = realStorage()

        val mockEngine = MockEngine {
            // A new login lands while the refresh request is in flight
            storage.saveTokens("login-access-token", "login-refresh-token", 900, "user-456")
            refreshOk()
        }

        val client = KaikuHttpClient.forTesting(storage, authState, mockEngine)

        assertEquals(RefreshResult.SUCCESS, client.forceRefresh())
        assertEquals("login-access-token", storage.getAccessToken())
        assertEquals("login-refresh-token", storage.getRefreshToken())
        assertEquals("user-456", storage.getUserId())
        verify(exactly = 0) { authState.setLoggedOut() }
    }

    @Test
    fun `rejected stale refresh 401 does not wipe a newer login`() = runTest {
        val storage = realStorage()

        val mockEngine = MockEngine {
            storage.saveTokens("login-access-token", "login-refresh-token", 900, "user-456")
            unauthorized()
        }

        val client = KaikuHttpClient.forTesting(storage, authState, mockEngine)

        assertEquals(RefreshResult.SUCCESS, client.forceRefresh())
        assertEquals("login-refresh-token", storage.getRefreshToken())
        verify(exactly = 0) { authState.setLoggedOut() }
    }

    @Test
    fun `rejected stale refresh 403 does not wipe a newer login`() = runTest {
        val storage = realStorage()

        val mockEngine = MockEngine {
            storage.saveTokens("login-access-token", "login-refresh-token", 900, "user-456")
            respond(
                content = """{"error": "forbidden"}""",
                status = HttpStatusCode.Forbidden,
                headers = headersOf(HttpHeaders.ContentType, "application/json")
            )
        }

        val client = KaikuHttpClient.forTesting(storage, authState, mockEngine)

        assertEquals(RefreshResult.SUCCESS, client.forceRefresh())
        assertEquals("login-refresh-token", storage.getRefreshToken())
        verify(exactly = 0) { authState.setLoggedOut() }
    }

    @Test
    fun `rejected refresh clears storage before logging out`() = runTest {
        val storage = realStorage()
        every { authState.setLoggedOut() } answers {
            // Observers of LoggedOut must not see live tokens
            assertNull(storage.getAccessToken())
            assertNull(storage.getRefreshToken())
        }

        val mockEngine = MockEngine { unauthorized() }

        val client = KaikuHttpClient.forTesting(storage, authState, mockEngine)

        assertEquals(RefreshResult.AUTH_REJECTED, client.forceRefresh())
        verify(exactly = 1) { authState.setLoggedOut() }
    }

    @Test
    fun `stale 401 is not replayed with a new login on another server`() = runTest {
        val storage = realStorage()
        val requests = mutableListOf<Pair<String, String?>>() // host+path, Authorization

        val mockEngine = MockEngine { request ->
            synchronized(requests) {
                requests += "${request.url.host}${request.url.encodedPath}" to
                    request.headers[HttpHeaders.Authorization]
            }
            when (request.url.encodedPath) {
                "/auth/refresh" -> {
                    // A new login to a different server lands while the refresh is pending
                    storage.saveServerUrl("https://other.example.com")
                    storage.saveTokens("login-access-token", "login-refresh-token", 900, "user-456")
                    refreshOk()
                }
                else -> unauthorized()
            }
        }

        val client = KaikuHttpClient.forTesting(storage, authState, mockEngine)

        val response = client.activeClient().get("/api/test")

        assertEquals(HttpStatusCode.Unauthorized, response.status)
        val apiRequests = requests.filter { it.first.endsWith("/api/test") }
        assertEquals("Original request must not be retried", 1, apiRequests.size)
        assertEquals("kaiku.example.com/api/test", apiRequests.single().first)
        assertEquals("Bearer expired-token", apiRequests.single().second)
        assertTrue(
            "No request may carry the new session's token to the old host",
            requests.none {
                it.first.startsWith("kaiku.example.com") &&
                    it.second == "Bearer login-access-token"
            }
        )
        // The new login is left intact
        assertEquals("login-refresh-token", storage.getRefreshToken())
        verify(exactly = 0) { authState.setLoggedOut() }
    }

    /** The server changes after the request got its address and before it goes out: it is not sent with the new token. */
    @Test
    fun `a request built for one server never carries the token of another`() = runTest {
        val storage = realStorage()
        var sent = 0
        val client = KaikuHttpClient.forTesting(storage, authState, MockEngine { sent++; unauthorized() }).activeClient()
        client.requestPipeline.intercept(io.ktor.client.request.HttpRequestPipeline.State) {
            storage.saveSession("https://other.example.com", "login-access-token", "login-refresh-token", 900, "user-456")
        }

        val failure = runCatching { client.get("/api/test") }.exceptionOrNull()

        assertTrue("$failure", failure is SessionChangedException)
        assertEquals(0, sent)
        assertEquals("login-refresh-token", storage.getRefreshToken())
    }

    @Test
    fun `401 retry happens after the same session rotated`() = runTest {
        val storage = realStorage()
        var apiCalls = 0

        val mockEngine = MockEngine { request ->
            when (request.url.encodedPath) {
                "/auth/refresh" -> refreshOk()
                else -> {
                    apiCalls++
                    if (request.headers[HttpHeaders.Authorization] == "Bearer new-access-token") {
                        respond(
                            content = """{"status": "ok"}""",
                            status = HttpStatusCode.OK,
                            headers = headersOf(HttpHeaders.ContentType, "application/json")
                        )
                    } else {
                        unauthorized()
                    }
                }
            }
        }

        val client = KaikuHttpClient.forTesting(storage, authState, mockEngine)

        assertEquals(HttpStatusCode.OK, client.activeClient().get("/api/test").status)
        assertEquals(2, apiCalls)
        assertEquals("new-refresh-token", storage.getRefreshToken())
    }

    @Test
    fun `tokens that could not be written are written before the next request goes out`() = runTest {
        val disk = InMemorySharedPreferences()
        val storage = TokenStorage(disk).apply {
            saveServerUrl("https://kaiku.example.com")
            saveTokens("access-1", "refresh-1", 900, "user-123")
        }
        disk.failingCommits = 1
        storage.saveTokensIfRefreshTokenIs("refresh-1", "access-2", "refresh-2", 900, "user-123")
        assertTrue(storage.isWriteOwed())
        var storedAtRequest: String? = null
        val client = KaikuHttpClient.forTesting(storage, authState, MockEngine {
            disk.restart()
            storedAtRequest = TokenStorage(disk).getRefreshToken()
            respond("{}", HttpStatusCode.OK, headersOf(HttpHeaders.ContentType, "application/json"))
        })

        client.activeClient().get("/api/test")

        assertEquals("refresh-2", storedAtRequest)
    }

    @Test
    fun `a refresh sends nothing once the session it read is signed out and the server changed`() = runTest {
        val storage = spyk(realStorage())
        var changed = false
        every { storage.getRefreshToken() } answers {
            val token = callOriginal()
            if (!changed) {
                changed = true
                storage.clear()
                storage.saveServerUrl("https://other.example.com")
            }
            token
        }
        val hosts = mutableListOf<String>()
        val client = KaikuHttpClient.forTesting(storage, authState, MockEngine { request ->
            hosts += request.url.host
            refreshOk()
        })

        client.forceRefresh()

        assertTrue(changed)
        assertEquals(emptyList<String>(), hosts)
    }

    @Test
    fun `a refresh repeated after a lost answer stays on the server its token is for`() = runTest {
        val storage = realStorage()
        val hosts = mutableListOf<String>()
        val client = KaikuHttpClient.forTesting(storage, authState, MockEngine { request ->
            hosts += request.url.host
            storage.saveServerUrl("https://other.example.com")
            throw IOException("connection reset")
        })

        client.forceRefresh()

        assertEquals(listOf("kaiku.example.com"), hosts)
    }

    @Test
    fun `without a known server neither a refresh nor a token goes out`() = runTest {
        val storage = TokenStorage(InMemorySharedPreferences()).apply { saveTokens("access-1", "refresh-1", 0, "user-123") }
        var sent = 0
        val client = KaikuHttpClient.forTesting(storage, authState, MockEngine {
            sent++
            refreshOk()
        })

        assertEquals(RefreshResult.NETWORK_ERROR, client.forceRefresh())
        val failure = runCatching { client.activeClient().get("https://kaiku.example.com/api/test") }.exceptionOrNull()

        assertTrue("$failure", failure is SessionChangedException)
        assertEquals(0, sent)
        assertEquals("refresh-1", storage.getRefreshToken())
        verify(exactly = 0) { authState.setLoggedOut() }
    }

    @Test
    fun `other 403 keeps the session`() = runTest {
        every { tokenStorage.getAccessToken() } returns "access-1"
        every { tokenStorage.getRefreshToken() } returns "refresh-1"

        val mockEngine = MockEngine {
            respond(
                content = """{"error":"FORBIDDEN","message":"server text"}""",
                status = HttpStatusCode.Forbidden,
                headers = headersOf(HttpHeaders.ContentType, "application/json")
            )
        }

        val response = createClient(mockEngine).activeClient().get("/api/guilds/g1/channels")

        assertEquals(HttpStatusCode.Forbidden, response.status)
        verify(exactly = 0) { tokenStorage.clear() }
        verify(exactly = 0) { authState.setLoggedOut() }
    }

    // ========================================================================
    // Client class header (C27 common rules: X-Kaiku-Client on every Android request)
    // ========================================================================

    @Test
    fun `every request carries X-Kaiku-Client android`() = runTest {
        stubTokenState("expired-token", expiresAtMillis = 0L)
        val seen = mutableListOf<Pair<String, String?>>()
        val mockEngine = MockEngine { request ->
            seen += request.url.encodedPath to request.headers["X-Kaiku-Client"]
            respond(
                content = if (request.url.encodedPath == "/auth/refresh") {
                    """{"access_token":"new","refresh_token":"r2","expires_in":900,"token_type":"Bearer"}"""
                } else {
                    """{"status":"ok"}"""
                },
                status = HttpStatusCode.OK,
                headers = headersOf(HttpHeaders.ContentType, "application/json")
            )
        }
        val client = createClient(mockEngine)

        client.activeClient().get("/api/test")
        client.activeClient().post("/api/test") { setBody("""{}""") }
        assertEquals(RefreshResult.SUCCESS, client.forceRefresh())

        assertEquals(listOf("/api/test", "/api/test", "/auth/refresh"), seen.map { it.first })
        seen.forEach { (path, header) -> assertEquals("header on $path", "android", header) }
    }
}
