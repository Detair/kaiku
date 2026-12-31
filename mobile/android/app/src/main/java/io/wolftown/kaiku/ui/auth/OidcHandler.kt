package io.wolftown.kaiku.ui.auth

import android.content.Context
import android.net.Uri
import androidx.browser.customtabs.CustomTabsIntent
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import java.util.logging.Logger
import javax.inject.Inject

/** What an OIDC callback may carry (C27, C29 delivery): a one-time code, or the server's error. */
sealed interface OidcCallback {
    data class Code(val code: String) : OidcCallback {
        override fun toString(): String = "OidcCallback.Code"
    }

    /** `?error=CODE`: the server's code (`INVALID_CREDENTIALS`, …), null if it is not one. */
    data class Error(val code: String?) : OidcCallback
}

/**
 * The OIDC sign-in through a Chrome Custom Tab (F3 OIDC variant, C27):
 *
 * 1. the sign-in screen fetches the native start
 *    `GET {server}/auth/oidc/authorize/{provider}?client_challenge=…` with
 *    `X-Kaiku-Client: android` ([io.wolftown.kaiku.data.api.LoginAttemptApi.oidcAuthorizeUrl];
 *    a Custom Tab cannot send that header, and without it the server answers
 *    400 `OIDC_CLIENT_OUTDATED`); the answer is JSON `{url}`, the provider page;
 * 2. [openProvider] opens that page; the provider and the server redirect to
 *    `kaiku://auth/callback?code=…`;
 * 3. [handleCallback] reads only that one-time code, which the screen redeems
 *    at `POST /auth/oidc/desktop/exchange {code, verifier}` for a `LoginStep`.
 *
 * The `client_challenge` is S256 of a verifier that only the sign-in screen
 * holds, in memory. A callback carrying tokens is refused whole: a link can
 * never sign the app in. Nothing about the flow is stored on disk.
 */
class OidcHandler @Inject constructor() {

    companion object {
        private const val SCHEME = "kaiku"
        private const val HOST = "auth"
        private const val PATH = "/callback"
        /** Parameters of the old token redirect; their presence voids the callback. */
        private val TOKEN_PARAMS = setOf("access_token", "refresh_token", "expires_in", "id_token", "token")
        private val logger = Logger.getLogger("OidcHandler")
        /** A server error code; anything else in `error` is not shown or mapped. */
        private val ERROR_CODE = Regex("^[A-Z][A-Z0-9_]{0,63}$")
    }

    /**
     * Opens the provider page of a native start (its `url`) in a Chrome Custom Tab.
     *
     * @param context Activity context needed to launch the Custom Tab
     * @param providerUrl The `url` of the start's answer (an `https` page)
     */
    fun openProvider(context: Context, providerUrl: String) {
        try {
            CustomTabsIntent.Builder().build().launchUrl(context, Uri.parse(providerUrl))
        } catch (e: Exception) {
            // Type only: the message names the provider page with the state of this sign-in.
            logger.warning("Failed to launch OIDC login: ${e.javaClass.simpleName}")
            throw e
        }
    }

    /** Whether [uri] is an OIDC callback deep link (`kaiku://auth/callback`). */
    fun isOidcCallback(uri: Uri): Boolean {
        return uri.scheme == SCHEME && uri.host == HOST && uri.path == PATH
    }

    /**
     * The one-time code of an OIDC callback, the server's error
     * (`?error=CODE`, for the form), or null: not a callback, no code, or any
     * token parameter (the pre-v1.0 token redirect), which installs nothing.
     */
    fun handleCallback(uri: Uri): OidcCallback? {
        if (!isOidcCallback(uri)) return null
        val names = uri.queryParameterNames
        if (names.any { it in TOKEN_PARAMS }) {
            logger.warning("OIDC callback with tokens refused")
            return null
        }
        uri.getQueryParameter("error")?.let { return OidcCallback.Error(it.takeIf(ERROR_CODE::matches)) }
        val code = uri.getQueryParameter("code")?.takeIf { it.isNotBlank() } ?: return null
        return OidcCallback.Code(code)
    }
}

/**
 * The OIDC callbacks from deep links, in memory only and in the order they came, until the sign-in
 * screen that started the flow (and holds its verifier) takes them. Only while such a start waits
 * ([expect]): a callback nobody waits for is dropped, and nothing is left for a later sign-in.
 *
 * What waits is never displaced by what comes later: of more than [MAX_CODES] codes the first stay,
 * and any other callback is kept only while nothing waits yet, beside the codes that follow it.
 */
object PendingOidcCallback {
    /** How many codes wait at most, here and behind the one that is being redeemed. */
    const val MAX_CODES = 8

    private val handler = OidcHandler()

    private val _pending = MutableStateFlow<List<Uri>>(emptyList())
    val pending: StateFlow<List<Uri>> = _pending.asStateFlow()

    /** The start that waits; compared by identity. */
    private var waiting: Any? = null

    /** [start] waits for its callback from now on, in place of any earlier one. */
    @Synchronized
    fun expect(start: Any) {
        waiting = start
        _pending.value = emptyList()
    }

    /** [start] does not wait any more; what came for it goes too. Another start is not touched. */
    @Synchronized
    fun stopExpecting(start: Any) {
        if (waiting === start) reset()
    }

    /** Nothing waits any more, whatever did. */
    @Synchronized
    internal fun reset() {
        waiting = null
        _pending.value = emptyList()
    }

    /** False when [uri] is dropped: nothing waits for it, or there is no room beside what came first. */
    @Synchronized
    fun post(uri: Uri): Boolean {
        if (waiting == null) return false
        val queued = _pending.value
        val room = if (isCode(uri)) queued.count(::isCode) < MAX_CODES else queued.isEmpty()
        if (room) _pending.value = queued + uri
        return room
    }

    /** The first of what came for [start], each at most once; null for a start that does not wait (any more). */
    @Synchronized
    fun take(start: Any): Uri? {
        if (waiting !== start) return null
        val first = _pending.value.firstOrNull() ?: return null
        _pending.value = _pending.value.drop(1)
        return first
    }

    private fun isCode(uri: Uri) = handler.handleCallback(uri) is OidcCallback.Code
}
