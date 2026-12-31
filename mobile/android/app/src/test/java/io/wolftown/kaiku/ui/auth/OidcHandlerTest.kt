package io.wolftown.kaiku.ui.auth

import android.content.Context
import android.net.Uri
import io.mockk.coEvery
import io.mockk.coVerify
import io.mockk.every
import io.mockk.mockk
import io.mockk.spyk
import io.mockk.verify
import io.wolftown.kaiku.R
import io.wolftown.kaiku.data.local.TokenStorage
import io.wolftown.kaiku.data.repository.AuthRepository
import io.wolftown.kaiku.domain.model.LoginStep
import io.wolftown.kaiku.domain.model.LoginStepStatus
import io.wolftown.kaiku.domain.model.User
import io.wolftown.kaiku.testutil.FakeLoginAttemptApi
import io.wolftown.kaiku.testutil.FakeLoginAttemptApi.Companion.attempt
import io.wolftown.kaiku.testutil.s256
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.TestScope
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
class OidcHandlerTest {

    private val server = "https://chat.example.com"
    private val tokenStorage: TokenStorage = mockk(relaxed = true)
    private val repo: AuthRepository = mockk(relaxed = true)
    private val api = FakeLoginAttemptApi()
    private val context: Context = mockk(relaxed = true)

    @Before
    fun setUp() {
        Dispatchers.setMain(StandardTestDispatcher())
        every { tokenStorage.getServerUrl() } returns server
        coEvery { repo.completeAttempt(any(), any()) } returns Result.success(User("u-1", "anna", "Anna"))
    }

    @After
    fun tearDown() {
        PendingOidcCallback.reset()
        Dispatchers.resetMain()
    }

    private fun callback(params: Map<String, String>): Uri = mockk {
        every { scheme } returns "kaiku"
        every { host } returns "auth"
        every { path } returns "/callback"
        every { queryParameterNames } returns params.keys
        every { getQueryParameter(any()) } answers { params[firstArg<String>()] }
    }

    private fun TestScope.vm(handler: OidcHandler) =
        LoginAttemptViewModel(api, repo, tokenStorage, handler, appScope = backgroundScope)

    @Test fun `oidc callback with tokens installs nothing`() = runTest {
        val handler = spyk(OidcHandler())
        every { handler.openProvider(any(), any()) } returns Unit
        val tokens = callback(mapOf("access_token" to "stolen-access", "refresh_token" to "stolen-refresh", "expires_in" to "900"))
        assertNull(handler.handleCallback(tokens))
        // A code next to tokens is refused as a whole.
        assertNull(handler.handleCallback(callback(mapOf("code" to "c", "access_token" to "stolen-access"))))
        // An error callback is not a code (it is reported, see below).
        assertEquals(OidcCallback.Error(null), handler.handleCallback(callback(mapOf("error" to "access_denied"))))

        val v = vm(handler)
        v.startOidc(context, "google")
        runCurrent()
        v.onOidcCallback(tokens)
        advanceUntilIdle()

        assertEquals(listOf("oidcStart:google"), api.calls)
        coVerify(exactly = 0) { repo.completeAttempt(any(), any()) }
        verify(exactly = 0) { tokenStorage.saveSession(any(), any(), any(), any(), any()) }
        assertNull(v.state.value.formError)
        assertNull(v.state.value.screen)
    }

    @Test fun `an error callback leaves the waiting sign-in its code, which is taken once`() = runTest {
        val handler = spyk(OidcHandler())
        every { handler.openProvider(any(), any()) } returns Unit
        api.exchangeStep = LoginStep(
            LoginStepStatus.CONFIRMATION_REQUIRED,
            attempt("a-oidc", "oidc", qr = "kaiku://login/v1?o=https%3A%2F%2Fchat.example.com&t=O1"),
        )
        val v = vm(handler)
        v.startOidc(context, "google")
        runCurrent()
        v.onOidcCallback(callback(mapOf("error" to "ACCOUNT_BANNED")))
        assertEquals(R.string.auth_login_banned, v.state.value.formError)

        v.onOidcCallback(callback(mapOf("code" to "one-time")))
        runCurrent()
        assertNull(v.state.value.formError)
        assertTrue(v.state.value.screen is LoginAttemptUi.ShowQr)

        v.onOidcCallback(callback(mapOf("code" to "another")))
        runCurrent()
        assertEquals(listOf("exchangeOidc:one-time"), api.calls.filter { it.startsWith("exchangeOidc") })
    }

    @Test fun `an error callback without a waiting sign-in changes nothing on the form`() = runTest {
        val v = vm(OidcHandler())
        v.onOidcCallback(callback(mapOf("error" to "ACCOUNT_BANNED")))
        advanceUntilIdle()
        assertNull(v.state.value.formError)
    }

    @Test fun `oidc code is exchanged with the attempt verifier`() = runTest {
        val handler = spyk(OidcHandler())
        every { handler.openProvider(any(), any()) } returns Unit
        api.exchangeStep = LoginStep(
            LoginStepStatus.CONFIRMATION_REQUIRED,
            attempt("a-oidc", "oidc", qr = "kaiku://login/v1?o=https%3A%2F%2Fchat.example.com&t=O1"),
        )
        val v = vm(handler)
        v.startOidc(context, "google")
        runCurrent()
        // The start was fetched (with the challenge), then its provider page opened.
        verify { handler.openProvider(context, "https://idp.example.com/authorize?state=s1") }
        assertEquals(false, v.state.value.busy)
        v.onOidcCallback(callback(mapOf("code" to "one-time")))
        runCurrent()

        assertEquals(listOf("oidcStart:google", "exchangeOidc:one-time"), api.calls.take(2))
        assertEquals(api.challenges.single(), s256(api.verifiers.first()))
        val ui = v.state.value.screen as LoginAttemptUi.ShowQr
        assertEquals(AttemptVia.OIDC, ui.via)
        // The attempt's polls carry the same verifier the start's challenge was made from.
        assertEquals(1, api.verifiers.toSet().size)
    }

    @Test fun `a callback without a waiting sign-in exchanges nothing`() = runTest {
        val v = vm(OidcHandler())
        val before = v.state.value
        v.onOidcCallback(callback(mapOf("code" to "one-time")))
        advanceUntilIdle()
        assertTrue(api.calls.isEmpty())
        assertEquals(before, v.state.value)
    }

    /**
     * Fable v1 final check, B1: the server hands a failed sign-in back as
     * `kaiku://auth/callback?error=CODE`; the form says why, through
     * [AuthErrorMapper.oidc], and nothing is exchanged.
     */
    @Test fun `an error callback shows the server's reason`() = runTest {
        val handler = spyk(OidcHandler())
        every { handler.openProvider(any(), any()) } returns Unit
        assertEquals(
            OidcCallback.Error("INVALID_CREDENTIALS"),
            handler.handleCallback(callback(mapOf("error" to "INVALID_CREDENTIALS"))),
        )
        for ((code, text) in listOf(
            "INVALID_CREDENTIALS" to R.string.auth_login_invalid_credentials,
            "OIDC_CLIENT_OUTDATED" to R.string.auth_login_client_outdated,
            "OIDC_ACCOUNT_NOT_FOUND" to R.string.auth_sso_account_not_found,
            "AUTH_METHOD_DISABLED" to R.string.auth_login_method_off,
            "SERVICE_UNAVAILABLE" to R.string.errors_server,
            // Anything the app has no words for: one fixed sentence.
            "OIDC_PROVIDER_ERROR" to R.string.auth_login_sso_unfinished,
            "access_denied" to R.string.auth_login_sso_unfinished,
        )) {
            val v = vm(handler)
            v.startOidc(context, "google")
            runCurrent()
            v.onOidcCallback(callback(mapOf("error" to code)))
            runCurrent()
            assertEquals(code, text, v.state.value.formError)
            assertFalse(v.state.value.busy)
        }
        assertTrue(api.calls.none { it.startsWith("exchangeOidc") })
    }

    /**
     * Codex v1 integration check, major 2: a refused start (an older server, or
     * no `{url}`) shows its error and opens no Custom Tab; no callback is awaited.
     */
    @Test fun `a refused oidc start opens nothing and says why`() = runTest {
        val handler = spyk(OidcHandler())
        every { handler.openProvider(any(), any()) } returns Unit
        api.oidcStartFailure = io.wolftown.kaiku.data.api.ApiException(
            io.ktor.http.HttpStatusCode.BadRequest, "outdated", code = "OIDC_CLIENT_OUTDATED",
        )
        val v = vm(handler)
        v.startOidc(context, "google")
        advanceUntilIdle()
        verify(exactly = 0) { handler.openProvider(any(), any()) }
        assertEquals(R.string.auth_login_client_outdated, v.state.value.formError)
        assertFalse(v.state.value.busy)
        v.onOidcCallback(callback(mapOf("code" to "one-time")))
        advanceUntilIdle()
        assertTrue(api.calls.none { it.startsWith("exchangeOidc") })
    }

    private fun waitingHandler() = spyk(OidcHandler()).also { every { it.openProvider(any(), any()) } returns Unit }

    private val confirmation = LoginStep(
        LoginStepStatus.CONFIRMATION_REQUIRED,
        attempt("a-oidc", "oidc", qr = "kaiku://login/v1?o=https%3A%2F%2Fchat.example.com&t=O1"),
    )

    /** An exchange that takes only [good]; [gate] holds the first one back. */
    private fun exchanging(good: String, gate: kotlinx.coroutines.CompletableDeferred<Unit>? = null) =
        object : io.wolftown.kaiku.data.api.LoginAttemptApi by api {
            override suspend fun exchangeOidc(code: String, verifier: String): LoginStep {
                api.calls += "exchangeOidc:$code"
                if (code != good) {
                    gate?.await()
                    throw io.wolftown.kaiku.testutil.apiError(400, "OIDC_CODE_INVALID")
                }
                return confirmation
            }
        }

    @Test fun `a code the server refuses leaves the sign-in waiting for its own`() = runTest {
        val v = LoginAttemptViewModel(exchanging("mine"), repo, tokenStorage, waitingHandler(), appScope = backgroundScope)
        v.startOidc(context, "google")
        runCurrent()
        v.onOidcCallback(callback(mapOf("code" to "other")))
        runCurrent()
        assertFalse(v.state.value.busy)
        assertNull(v.state.value.screen)

        v.onOidcCallback(callback(mapOf("code" to "mine")))
        runCurrent()
        assertTrue(v.state.value.screen is LoginAttemptUi.ShowQr)
    }

    @Test fun `its own code is not lost while another one is being asked about`() = runTest {
        val gate = kotlinx.coroutines.CompletableDeferred<Unit>()
        val v = LoginAttemptViewModel(exchanging("mine", gate), repo, tokenStorage, waitingHandler(), appScope = backgroundScope)
        v.startOidc(context, "google")
        runCurrent()
        v.onOidcCallback(callback(mapOf("code" to "other")))
        runCurrent()
        v.onOidcCallback(callback(mapOf("code" to "mine")))
        gate.complete(Unit)
        runCurrent()
        assertTrue(v.state.value.screen is LoginAttemptUi.ShowQr)
    }

    @Test fun `the wait ends with the time, another way of signing in, and the screen`() = runTest {
        for (end in listOf<suspend (LoginAttemptViewModel) -> Unit>(
            { kotlinx.coroutines.delay(LoginAttemptViewModel.OIDC_WAIT_MS + 1) },
            // The phone slept: the timer did not run, the clock went on.
            { it.now = { java.time.Instant.now().plusMillis(LoginAttemptViewModel.OIDC_WAIT_MS) } },
            { it.setPasskeyRunning(true) },
            { it.startQr() },
            { it.signInWithPassword("anna", "pw") },
            { it.screenLeft() },
            { it.leave() },
        )) {
            api.loginStep = confirmation
            val v = vm(waitingHandler())
            v.startOidc(context, "google")
            runCurrent()
            end(v)
            runCurrent()
            api.calls.clear()
            val before = v.state.value
            v.onOidcCallback(callback(mapOf("code" to "late")))
            v.onOidcCallback(callback(mapOf("error" to "ACCOUNT_BANNED")))
            runCurrent()
            assertTrue(api.calls.none { it.startsWith("exchangeOidc") })
            assertEquals(before, v.state.value)
        }
    }

    @Test fun `a link is kept only while a provider sign-in waits`() = runTest {
        val uri = callback(mapOf("error" to "ACCOUNT_BANNED"))
        assertFalse(PendingOidcCallback.post(uri))
        assertTrue(PendingOidcCallback.pending.value.isEmpty())

        val v = vm(waitingHandler())
        v.startOidc(context, "google")
        runCurrent()
        assertTrue(PendingOidcCallback.post(uri))
        runCurrent()
        assertEquals(R.string.auth_login_banned, v.state.value.formError)

        // Posted, not taken yet, and the screen is left: nothing is left over for the next one.
        assertTrue(PendingOidcCallback.post(uri))
        v.screenLeft()
        assertTrue(PendingOidcCallback.pending.value.isEmpty())
        assertFalse(PendingOidcCallback.post(uri))
    }

    @Test fun `what came first keeps its place in the queue`() {
        val start = Any()
        fun code(i: Int) = callback(mapOf("code" to "c$i"))
        val error = callback(mapOf("error" to "ACCOUNT_BANNED"))
        PendingOidcCallback.expect(start)
        val codes = (1..PendingOidcCallback.MAX_CODES).map(::code)
        // An error that waits alone is kept, but takes no code's place.
        assertTrue(PendingOidcCallback.post(error))
        for (c in codes) assertTrue(PendingOidcCallback.post(c))
        assertFalse(PendingOidcCallback.post(code(99)))
        assertFalse(PendingOidcCallback.post(error))
        assertEquals(listOf(error) + codes, generateSequence { PendingOidcCallback.take(start) }.toList())
        assertNull(PendingOidcCallback.take(Any()))
    }

    @Test fun `many later codes do not push out the one that came first`() = runTest {
        val gate = kotlinx.coroutines.CompletableDeferred<Unit>()
        val v = LoginAttemptViewModel(exchanging("mine", gate), repo, tokenStorage, waitingHandler(), appScope = backgroundScope)
        v.startOidc(context, "google")
        runCurrent()
        for (code in listOf("other", "mine") + (1..20).map { "later$it" }) v.onOidcCallback(callback(mapOf("code" to code)))
        v.onOidcCallback(callback(mapOf("error" to "ACCOUNT_BANNED")))
        gate.complete(Unit)
        runCurrent()
        assertTrue(v.state.value.screen is LoginAttemptUi.ShowQr)
        assertEquals(listOf("exchangeOidc:other", "exchangeOidc:mine"), api.calls.filter { it.startsWith("exchangeOidc") })
    }

    @Test fun `leaving the screen and the time limit stop a running exchange`() = runTest {
        for (end in listOf<suspend (LoginAttemptViewModel) -> Unit>(
            { it.screenLeft() },
            { kotlinx.coroutines.delay(LoginAttemptViewModel.OIDC_WAIT_MS + 1) },
            { it.setPasskeyRunning(true) },
        )) {
            api.calls.clear()
            val gate = kotlinx.coroutines.CompletableDeferred<Unit>()
            val v = LoginAttemptViewModel(exchanging("mine", gate), repo, tokenStorage, waitingHandler(), appScope = backgroundScope)
            v.startOidc(context, "google")
            runCurrent()
            v.onOidcCallback(callback(mapOf("code" to "other")))
            v.onOidcCallback(callback(mapOf("code" to "mine")))
            runCurrent()
            assertTrue(v.state.value.busy)

            end(v)
            gate.complete(Unit)
            runCurrent()

            assertEquals(LoginAttemptState(), v.state.value)
            assertEquals(listOf("exchangeOidc:other"), api.calls.filter { it.startsWith("exchangeOidc") })
        }
    }

    @Test fun `leaving the screen stops a start that still runs`() = runTest {
        val gate = kotlinx.coroutines.CompletableDeferred<Unit>()
        val slow = object : io.wolftown.kaiku.data.api.LoginAttemptApi by api {
            override suspend fun oidcAuthorizeUrl(providerSlug: String, clientChallenge: String): String {
                gate.await()
                return api.oidcAuthorizeUrl(providerSlug, clientChallenge)
            }
        }
        val handler = waitingHandler()
        val v = LoginAttemptViewModel(slow, repo, tokenStorage, handler, appScope = backgroundScope)
        v.startOidc(context, "google")
        runCurrent()
        v.screenLeft()
        gate.complete(Unit)
        runCurrent()
        verify(exactly = 0) { handler.openProvider(any(), any()) }
        assertEquals(LoginAttemptState(), v.state.value)
        assertFalse(PendingOidcCallback.post(callback(mapOf("code" to "late"))))
    }

    /** The phone slept during the exchange: the timer did not run, the clock went on. */
    @Test fun `an answer after the time limit is not used and no further code is tried`() = runTest {
        for (first in listOf("mine", "other")) {
            api.calls.clear()
            val answer = kotlinx.coroutines.CompletableDeferred<Unit>()
            val slow = object : io.wolftown.kaiku.data.api.LoginAttemptApi by api {
                override suspend fun exchangeOidc(code: String, verifier: String): LoginStep {
                    api.calls += "exchangeOidc:$code"
                    answer.await()
                    if (code != "mine") throw io.wolftown.kaiku.testutil.apiError(400, "OIDC_CODE_INVALID")
                    return confirmation
                }
            }
            val v = LoginAttemptViewModel(slow, repo, tokenStorage, waitingHandler(), appScope = backgroundScope)
            v.startOidc(context, "google")
            runCurrent()
            v.onOidcCallback(callback(mapOf("code" to first)))
            v.onOidcCallback(callback(mapOf("code" to "mine")))
            runCurrent()
            v.now = { java.time.Instant.now().plusMillis(LoginAttemptViewModel.OIDC_WAIT_MS) }
            answer.complete(Unit)
            runCurrent()

            assertFalse(v.state.value.busy)
            assertNull(v.state.value.screen)
            assertEquals(listOf("exchangeOidc:$first"), api.calls.filter { it.startsWith("exchangeOidc") })
            // The attempt that answer made does not stay open at the server.
            assertEquals(first == "mine", "cancel:a-oidc" in api.calls)
        }
    }
}
