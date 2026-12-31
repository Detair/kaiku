package io.wolftown.kaiku.data.api

import io.ktor.client.*
import io.ktor.client.call.*
import io.ktor.client.engine.*
import io.ktor.client.engine.okhttp.*
import io.ktor.client.plugins.*
import io.ktor.client.plugins.contentnegotiation.*
import io.ktor.client.request.*
import io.ktor.client.statement.*
import io.ktor.http.*
import io.ktor.serialization.kotlinx.json.*
import io.ktor.util.*
import io.wolftown.kaiku.data.KaikuJson
import io.wolftown.kaiku.data.auth.RefreshResult
import io.wolftown.kaiku.data.auth.SessionEndLog
import io.wolftown.kaiku.data.auth.TokenRefresher
import io.wolftown.kaiku.data.local.AuthSession
import io.wolftown.kaiku.data.local.AuthState
import io.wolftown.kaiku.data.local.TokenStorage
import io.wolftown.kaiku.domain.model.AuthResponse
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.serialization.Serializable
import okhttp3.ConnectionSpec
import java.util.logging.Logger
import javax.inject.Inject

/** Request body for the token refresh endpoint. */
@Serializable
internal data class RefreshRequest(val refreshToken: String)

/**
 * Configured Ktor [HttpClient] wrapper for all Kaiku API calls.
 *
 * Provides:
 * - Content negotiation with [KaikuJson] (snake_case)
 * - Base URL from [TokenStorage.getServerUrl]
 * - Automatic Bearer token injection
 * - Transparent 401 -> refresh -> retry flow
 * - Mutex-guarded refresh to prevent concurrent refresh storms
 * - [TokenRefresher] for proactive refreshes (shares the same mutex)
 * - C4 fallback: a 403 `PASSWORD_CHANGE_REQUIRED` (or a refresh response with
 *   `password_change_required`) ends the stored session, so the user signs in
 *   again and gets the change-password screen
 *
 * The refresh request itself is issued through [activeClient] (with
 * [SkipAuthInterceptor] set), so it uses the configured server URL and JSON
 * content type from `defaultRequest`.
 */
class KaikuHttpClient @Inject constructor(
    private val tokenStorage: TokenStorage,
    private val authState: AuthState,
    private val tls13Spec: ConnectionSpec,
    /** Why a refresh ended the session (C27 `SESSION_REUSED`, `SESSION_EXPIRED`), for "Confirm it's you". */
    private val sessionEndLog: SessionEndLog = SessionEndLog(),
) : TokenRefresher {

    internal companion object {
        private val logger = Logger.getLogger("KaikuHttpClient")

        /** C4 error code for a session that must change its password first. */
        internal const val PASSWORD_CHANGE_REQUIRED = "PASSWORD_CHANGE_REQUIRED"

        /** C27 client-class header and the Android value. */
        const val CLIENT_HEADER = "X-Kaiku-Client"
        const val CLIENT_ANDROID = "android"

        /** Limit for one refresh request with its whole answer, however slowly that trickles in. */
        internal const val REFRESH_TIMEOUT_MS = 10_000L

        /** Pause before a refresh without a usable answer is sent once more. */
        internal const val REFRESH_REPEAT_MS = 1_000L

        /**
         * Attribute key to mark requests that skip the auth interceptor: no stored
         * Bearer token is attached (an explicit one stays), no 401 refresh/retry
         * and no C4 handling. Used by the refresh call and by explicit-bearer calls.
         */
        internal val SkipAuthInterceptor = AttributeKey<Boolean>("SkipAuthInterceptor")

        /**
         * Binds a request to the session ([AuthSession.LoggedIn.sessionId]) it
         * was started in: if another session (or none) is current when it is
         * about to be sent, it is not sent and [SessionChangedException] is
         * thrown, so it can never go out with another account's token.
         */
        internal val RequiredSessionId = AttributeKey<Long>("RequiredSessionId")

        /**
         * Creates a [KaikuHttpClient] with a custom engine (for testing with MockEngine).
         */
        fun forTesting(
            tokenStorage: TokenStorage,
            authState: AuthState,
            engine: HttpClientEngine
        ): KaikuHttpClient {
            // ConnectionSpec is unused for MockEngine; provide MODERN_TLS as placeholder.
            return KaikuHttpClient(tokenStorage, authState, ConnectionSpec.MODERN_TLS).apply {
                testClient = createConfiguredClient(engine)
            }
        }
    }

    private val refreshMutex = Mutex()

    /** The refresh token whose refresh got no answer. */
    @Volatile
    private var owedFor: String? = null
    private val _refreshOwed = MutableStateFlow(false)
    override val refreshOwed: StateFlow<Boolean> = _refreshOwed.asStateFlow()

    val httpClient: HttpClient = createConfiguredClient(OkHttp.create {
        config {
            connectionSpecs(listOf(tls13Spec))
            // Explicit (OkHttp's default): every long-poll `wait` stays below it (LongPoll).
            readTimeout(LongPoll.READ_TIMEOUT_SECONDS, java.util.concurrent.TimeUnit.SECONDS)
            // No redirect is followed, here or below (see createConfiguredClient).
            followRedirects(false)
            followSslRedirects(false)
            // A request marked "sent once" never reaches the server a second time.
            addNetworkInterceptor(OneShotRequests())
        }
    })

    @Volatile
    private var testClient: HttpClient? = null

    /** Returns the active [HttpClient] (test override or production OkHttp). */
    internal fun activeClient(): HttpClient = testClient ?: httpClient

    private fun createConfiguredClient(engine: HttpClientEngine): HttpClient {
        val client = HttpClient(engine) {
            // An answer is the server's own or none: a redirect is never followed (also not to
            // another path or host), so a redirected request fails with its redirect status
            // instead of taking another host's answer as the server's. The server probe works the
            // same way: the address typed in must be the server itself.
            followRedirects = false
            install(ContentNegotiation) {
                json(KaikuJson)
            }

            defaultRequest {
                val serverUrl = tokenStorage.getServerUrl()
                if (serverUrl != null) {
                    url(serverUrl)
                }
                contentType(ContentType.Application.Json)
                // C27 client class: the server answers native sign-ins with body tokens
                // and records `android` on the session. Sent on every request, refresh included.
                header(CLIENT_HEADER, CLIENT_ANDROID)
            }
        }

        client.plugin(HttpSend).intercept { request ->
            // Skip auth logic for internal requests (e.g. token refresh)
            if (request.attributes.getOrNull(SkipAuthInterceptor) == true) {
                return@intercept execute(request)
            }

            // Capture the session this request belongs to. Read the generation
            // before the token: a login landing in between makes the generation
            // look stale (safe: no retry), never the other way round.
            val generationAtRequest = tokenStorage.getSessionGeneration()
            val serverUrlAtRequest = tokenStorage.getServerUrl()

            val requiredSession = request.attributes.getOrNull(RequiredSessionId)
            if (requiredSession != null && currentSessionId() != requiredSession) throw SessionChangedException()

            // Attach Bearer token if available
            tokenStorage.getAccessToken()?.let { token ->
                request.headers[HttpHeaders.Authorization] = "Bearer $token"
            }
            // Checked again after reading the token: it belongs to the bound session
            // only if that session was current on both sides of the read.
            if (requiredSession != null && currentSessionId() != requiredSession) throw SessionChangedException()

            val originalCall = execute(request)

            if (handledPasswordChangeRequired(originalCall.response, generationAtRequest, serverUrlAtRequest)) {
                return@intercept originalCall
            }

            if (originalCall.response.status != HttpStatusCode.Unauthorized) {
                return@intercept originalCall
            }

            val tokenUsedInRequest =
                request.headers[HttpHeaders.Authorization]?.removePrefix("Bearer ")

            val retry = refreshMutex.withLock {
                if (!isSameSession(generationAtRequest, serverUrlAtRequest)) {
                    // Logged out, logged in again or server changed since this
                    // request was sent: never replay it with another session's token.
                    false
                } else {
                    val currentToken = tokenStorage.getAccessToken()
                    if (currentToken != null && currentToken != tokenUsedInRequest) {
                        // Same session, token already rotated by another caller
                        true
                    } else {
                        refreshLocked() == Outcome.ROTATED
                    }
                }
            }

            if (!retry) {
                return@intercept originalCall
            }

            // Retry original request with the rotated token, but only if the
            // session is still the one the request started from (the retry
            // reuses the original, already resolved URL).
            val newToken = tokenStorage.getAccessToken()
            if (newToken == null || !isSameSession(generationAtRequest, serverUrlAtRequest)) {
                return@intercept originalCall
            }
            request.headers[HttpHeaders.Authorization] = "Bearer $newToken"
            // A 401 says the request was not processed: a request that is sent once goes out
            // again as a new request, under a new mark.
            if (request.headers.contains(OneShotRequests.HEADER)) request.headers[OneShotRequests.HEADER] = java.util.UUID.randomUUID().toString()
            val retryCall = execute(request)
            // The retry is terminal too: a C4 refusal ends the session, no further retry.
            handledPasswordChangeRequired(retryCall.response, generationAtRequest, serverUrlAtRequest)
            retryCall
        }

        return client
    }

    private fun currentSessionId(): Long? = (authState.session.value as? AuthSession.LoggedIn)?.sessionId

    override suspend fun ensureFresh(minValidityMs: Long): RefreshResult {
        if (isValidFor(minValidityMs)) return RefreshResult.SUCCESS
        return refreshMutex.withLock {
            // Double-check: another caller may have refreshed while we waited
            if (isValidFor(minValidityMs)) RefreshResult.SUCCESS else refreshLocked().result
        }
    }

    override suspend fun forceRefresh(): RefreshResult {
        val tokenBefore = tokenStorage.getAccessToken()
        return refreshMutex.withLock {
            // Double-check: another caller may have rotated the token while we waited
            val currentToken = tokenStorage.getAccessToken()
            if (currentToken != null && currentToken != tokenBefore) {
                RefreshResult.SUCCESS
            } else {
                refreshLocked().result
            }
        }
    }

    /**
     * Internal refresh outcome. Distinguishes a rotation of the session the
     * refresh started from ([ROTATED], the only outcome that allows replaying a
     * request) from finding a different session ([SESSION_CHANGED]) or a session
     * ended by someone else ([SESSION_ENDED]).
     */
    private enum class Outcome(val result: RefreshResult) {
        ROTATED(RefreshResult.SUCCESS),
        SESSION_CHANGED(RefreshResult.SUCCESS),
        SESSION_ENDED(RefreshResult.NO_SESSION),
        AUTH_REJECTED(RefreshResult.AUTH_REJECTED),
        NETWORK_ERROR(RefreshResult.NETWORK_ERROR),
        NO_SESSION(RefreshResult.NO_SESSION),
    }

    /**
     * True if a 403 body carries the C4 code `PASSWORD_CHANGE_REQUIRED`. Ktor 3
     * keeps the response body in memory, so the caller can still read it.
     */
    private suspend fun isPasswordChangeRequired(response: HttpResponse): Boolean =
        try {
            normalizeErrorCode(KaikuJson.decodeFromString<ApiErrorResponse>(response.bodyAsText()).error) ==
                PASSWORD_CHANGE_REQUIRED
        } catch (e: kotlin.coroutines.cancellation.CancellationException) {
            throw e
        } catch (_: Exception) {
            false
        }

    /**
     * If [response] is a C4 refusal, ends the request's session (see
     * [endSessionForPasswordChange]) and returns true.
     */
    private suspend fun handledPasswordChangeRequired(
        response: HttpResponse,
        generation: Long,
        serverUrl: String?
    ): Boolean {
        if (response.status != HttpStatusCode.Forbidden || !isPasswordChangeRequired(response)) return false
        endSessionForPasswordChange(generation, serverUrl)
        return true
    }

    /**
     * The server says the stored session can't be used until the password is
     * changed (it changed server-side after login). Clear it and log out; the
     * user signs in again and is sent to the change-password screen. Nothing is
     * done when no session is stored or the request belonged to an older
     * session: the refresh token is read before the session check and the clear
     * is conditional on it, so a login landing at any point is never wiped.
     */
    private suspend fun endSessionForPasswordChange(generation: Long, serverUrl: String?) {
        refreshMutex.withLock {
            val refreshToken = tokenStorage.getRefreshToken()
            if (!isSameSession(generation, serverUrl)) return@withLock
            if (refreshToken == null && tokenStorage.getAccessToken() == null) return@withLock
            if (!tokenStorage.clearIfRefreshTokenIs(refreshToken)) return@withLock
            logger.warning("Server requires a password change, ending the session")
            authState.setLoggedOut()
        }
    }

    private fun isSameSession(generation: Long, serverUrl: String?): Boolean =
        tokenStorage.getSessionGeneration() == generation &&
            tokenStorage.getServerUrl() == serverUrl

    private fun isValidFor(minValidityMs: Long): Boolean {
        if (tokenStorage.getAccessToken() == null) return false
        val owed = owedFor
        if (owed != null && owed == tokenStorage.getRefreshToken()) return false
        val remaining = tokenStorage.getAccessTokenExpiresAtMillis() - System.currentTimeMillis()
        return remaining >= minValidityMs
    }

    /**
     * Classifies storage after the refresh token turned out to differ from the
     * one a refresh started with: empty means someone else ended the session,
     * anything else is a newer session that must be left untouched.
     */
    private fun changedSession(): Outcome =
        if (tokenStorage.getRefreshToken() == null && tokenStorage.getAccessToken() == null) {
            Outcome.SESSION_ENDED
        } else {
            Outcome.SESSION_CHANGED
        }

    /**
     * Ends the session the refresh started from, but only if it is still the
     * stored one (atomic in [TokenStorage]). Clears before logging out so no
     * LoggedOut observer can read live tokens.
     */
    private fun endSessionIfStill(sentRefreshToken: String?, onEnded: Outcome): Outcome {
        if (!tokenStorage.clearIfRefreshTokenIs(sentRefreshToken)) return changedSession()
        authState.setLoggedOut()
        return onEnded
    }

    /**
     * Refreshes the tokens. Must be called while holding [refreshMutex].
     *
     * Ends the session (clear stored tokens, then logout) on
     * [Outcome.AUTH_REJECTED] and [Outcome.NO_SESSION], only if the stored
     * refresh token is still the one the refresh started from.
     */
    private suspend fun refreshLocked(): Outcome {
        val refreshToken = tokenStorage.getRefreshToken()
            // A session that is stored but cannot be read right now is not a missing one.
            ?: return if (tokenStorage.sessionUnreadable()) Outcome.NETWORK_ERROR else endSessionIfStill(null, Outcome.NO_SESSION)
        // The server spends the refresh token as soon as it answers, so a
        // caller that goes away (screen left, worker stopped) must not lose
        // the new one: the refresh finishes and is stored regardless.
        return withContext(NonCancellable) {
            var outcome = refreshInTime(refreshToken)
            if (outcome == Outcome.NETWORK_ERROR && tokenStorage.getRefreshToken() == refreshToken) {
                // The answer may have been lost on the way: the server repeats
                // it for the same token for two minutes, so ask again at once.
                delay(REFRESH_REPEAT_MS)
                outcome = if (tokenStorage.getRefreshToken() == refreshToken) refreshInTime(refreshToken) else changedSession()
            }
            owedFor = refreshToken.takeIf { outcome == Outcome.NETWORK_ERROR }
            _refreshOwed.value = owedFor != null
            outcome
        }
    }

    /** [performRefresh] with a limit in real time; the read timeout only bounds the gaps between bytes. */
    private suspend fun refreshInTime(refreshToken: String): Outcome =
        withContext(Dispatchers.IO) {
            withTimeoutOrNull(REFRESH_TIMEOUT_MS) { performRefresh(refreshToken) } ?: Outcome.NETWORK_ERROR
        }

    /**
     * Performs the token refresh request through the configured client.
     *
     * Status mapping: 2xx → tokens saved atomically if the stored refresh token
     * is still [refreshToken] ([Outcome.ROTATED]); 401/403 → session ended if
     * still current ([Outcome.AUTH_REJECTED]); 400, 5xx, other non-2xx and
     * exceptions → [Outcome.NETWORK_ERROR] (session kept). If the stored refresh
     * token changed while the request was in flight (logout or new login), the
     * response is discarded and nothing is written or cleared.
     */
    private suspend fun performRefresh(refreshToken: String): Outcome {
        return try {
            val response = activeClient().post("/auth/refresh") {
                // Skip the auth interceptor: no Bearer header, no 401 recursion
                attributes.put(SkipAuthInterceptor, true)
                contentType(ContentType.Application.Json)
                setBody(RefreshRequest(refreshToken))
            }
            val status = response.status

            if (status == HttpStatusCode.Unauthorized || status == HttpStatusCode.Forbidden) {
                val code = try {
                    normalizeErrorCode(KaikuJson.decodeFromString<ApiErrorResponse>(response.bodyAsText()).error)
                } catch (e: kotlin.coroutines.cancellation.CancellationException) {
                    throw e
                } catch (_: Exception) {
                    null
                }
                // Only the session that sent this refresh token may be ended.
                val outcome = endSessionIfStill(refreshToken, Outcome.AUTH_REJECTED)
                if (outcome == Outcome.AUTH_REJECTED) sessionEndLog.record(code)
                return outcome
            }

            if (!status.isSuccess()) {
                logger.warning("Token refresh failed with HTTP ${status.value}")
                return Outcome.NETWORK_ERROR
            }

            val authResponse = response.body<AuthResponse>()

            if (authResponse.passwordChangeRequired) {
                // C4: the session can't be used until the password is changed.
                // Signing in again leads to the change-password screen.
                logger.warning("Token refresh reports a pending password change, ending the session")
                return endSessionIfStill(refreshToken, Outcome.AUTH_REJECTED)
            }

            // Use existing userId since the refresh response does not include it
            val userId = tokenStorage.getUserId()
                ?: return if (tokenStorage.getRefreshToken() == refreshToken) {
                    Outcome.NETWORK_ERROR
                } else {
                    changedSession()
                }

            val saved = tokenStorage.saveTokensIfRefreshTokenIs(
                expectedRefreshToken = refreshToken,
                accessToken = authResponse.accessToken,
                refreshToken = authResponse.refreshToken ?: refreshToken,
                expiresIn = authResponse.expiresIn,
                userId = userId
            )
            if (saved) Outcome.ROTATED else changedSession()
        } catch (e: kotlin.coroutines.cancellation.CancellationException) {
            throw e
        } catch (e: Exception) {
            // Log the exception type only: decoding errors can echo the response
            // body, which contains tokens.
            logger.warning("Token refresh failed: ${e.javaClass.simpleName}")
            Outcome.NETWORK_ERROR
        }
    }
}

/** A session-bound request was not sent because its session is no longer current. */
class SessionChangedException : java.io.IOException("session changed; request not sent")
