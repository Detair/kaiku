package io.wolftown.kaiku.data.local

import android.content.SharedPreferences
import io.wolftown.kaiku.data.session.SessionEndHook
import java.io.IOException
import java.security.GeneralSecurityException
import java.util.logging.Logger
import javax.inject.Inject

/**
 * Persists the session tokens.
 *
 * All token writers ([saveTokens], [saveTokensIfRefreshTokenIs], [clear],
 * [clearIfRefreshTokenIs], [saveServerUrl]) are synchronized on this instance,
 * so the conditional variants used by the token refresh are atomic with respect
 * to login and logout.
 *
 * [getSessionGeneration] changes whenever a different session may start (login,
 * logout, server change) but not when a refresh rotates the current session's
 * tokens. Callers capture it to detect that the session they started from is gone.
 *
 * Every read tolerates a damaged encrypted store (key lost after a restore or an
 * OS update): the store is reset through the same synchronized path as a logout
 * (new session generation), the read returns null, and
 * [consumeStorageResetNotice] reports the reset once so the UI can ask the
 * person to sign in again. Readers take the monitor only on that failure path.
 */
class TokenStorage internal constructor(
    private val prefs: SharedPreferences,
    /**
     * Plain (unencrypted) preferences holding the reset notice, so it outlives
     * the process and a damaged secure store. Null keeps it in memory only.
     */
    private val noticeStore: SharedPreferences?,
    /**
     * Runs when a new session is stored or the stored one is removed (a sign-in,
     * a logout): a move of the old store's session still pending after a failed
     * write is void from then on (Codex r3), so an old session never comes back.
     */
    private val sessionChanged: () -> Unit = {},
) {

    @Inject
    constructor(prefs: SharedPreferences) : this(prefs, null)

    companion object {
        private const val KEY_ACCESS_TOKEN = "access_token"
        private const val KEY_REFRESH_TOKEN = "refresh_token"
        private const val KEY_EXPIRES_AT = "expires_at"
        private const val KEY_USER_ID = "user_id"
        private const val KEY_SERVER_URL = "server_url"

        /**
         * Every key this class stores, for the one-time move out of the old store. The old
         * OIDC PKCE values are not among them: a sign-in verifier lives in memory only (C27).
         */
        val STORED_KEYS = listOf(
            KEY_ACCESS_TOKEN, KEY_REFRESH_TOKEN, KEY_EXPIRES_AT, KEY_USER_ID, KEY_SERVER_URL,
        )

        /** Key in the notice store; also set by the module when the store was recreated at open. */
        const val KEY_RESET_NOTICE = "storage_was_reset"
        private val logger = Logger.getLogger("TokenStorage")
    }

    @Volatile
    private var sessionGeneration = 0L

    @Volatile
    private var storageResetNotice = false

    private fun noticePending(): Boolean =
        noticeStore?.getBoolean(KEY_RESET_NOTICE, false) ?: storageResetNotice

    private fun setNoticePending(pending: Boolean) {
        storageResetNotice = pending
        noticeStore?.edit()?.putBoolean(KEY_RESET_NOTICE, pending)?.commit()
    }

    /**
     * True once after the stored session was lost to a damaged store, so the UI
     * can ask the person to sign in again. Returns false on every later call.
     * The flag is durable (see [noticeStore]), so it survives process death
     * until it is consumed.
     */
    @Synchronized
    fun consumeStorageResetNotice(): Boolean {
        val pending = noticePending()
        if (pending) setNoticePending(false)
        return pending
    }

    /**
     * Runs [read]; on a storage failure tries to recover (see
     * [recoverFromReadFailure]) and returns [fallback] if the store had to be reset.
     */
    private fun <T> readOr(fallback: T, read: () -> T): T {
        val generation = sessionGeneration
        return try {
            read()
        } catch (e: GeneralSecurityException) {
            recoverFromReadFailure(generation, e, fallback, read)
        } catch (e: IOException) {
            recoverFromReadFailure(generation, e, fallback, read)
        } catch (e: SecurityException) {
            recoverFromReadFailure(generation, e, fallback, read)
        }
    }

    /**
     * Under the monitor, so no writer is mid-commit: gives up when the session
     * changed since the failed read ([generationAtRead]), and otherwise reads
     * once more, because a login that committed after the failed read replaced
     * the damaged value. Only a read that still fails wipes the session data.
     */
    @Synchronized
    private fun <T> recoverFromReadFailure(
        generationAtRead: Long,
        cause: Exception,
        fallback: T,
        read: () -> T,
    ): T {
        if (sessionGeneration != generationAtRead) return fallback
        try {
            return read()
        } catch (_: GeneralSecurityException) {
        } catch (_: IOException) {
        } catch (_: SecurityException) {
        }
        // Type only: the message could describe stored data.
        logger.warning("Secure storage unreadable (${cause::class.simpleName}), resetting session data")
        // The session is removed: what belongs to it ends first.
        SessionEndHook.beforeSessionEnds()
        sessionGeneration++
        val cleared = try {
            val editor = prefs.edit()
                .remove(KEY_ACCESS_TOKEN)
                .remove(KEY_REFRESH_TOKEN)
                .remove(KEY_EXPIRES_AT)
                .remove(KEY_USER_ID)
            // The server address stays so the person lands on sign-in, unless it is itself unreadable.
            if (!isReadable { prefs.getString(KEY_SERVER_URL, null) }) editor.remove(KEY_SERVER_URL)
            editor.commit()
        } catch (e: RuntimeException) {
            false
        }
        if (!cleared) logger.warning("Failed to reset secure storage")
        setNoticePending(true)
        return fallback
    }

    /** [read], or null when the store cannot read it; never resets anything. */
    private inline fun <T> peek(read: () -> T): T? = try {
        read()
    } catch (_: GeneralSecurityException) {
        null
    } catch (_: IOException) {
        null
    } catch (_: SecurityException) {
        null
    }

    private inline fun isReadable(read: () -> Unit): Boolean = try {
        read()
        true
    } catch (_: GeneralSecurityException) {
        false
    } catch (_: IOException) {
        false
    } catch (_: SecurityException) {
        false
    }

    /** Changes on login, logout and server change; unchanged by a refresh rotation. */
    fun getSessionGeneration(): Long = sessionGeneration

    /** Stores a new session (login). Starts a new session generation. */
    @Synchronized
    fun saveTokens(
        accessToken: String,
        refreshToken: String?,
        expiresIn: Int,
        userId: String
    ) {
        // A stored session is replaced: what belongs to it ends first, like at a removal.
        if (prefs.contains(KEY_ACCESS_TOKEN) || prefs.contains(KEY_REFRESH_TOKEN)) SessionEndHook.beforeSessionEnds()
        // Bump before writing, so a reader that sees the new tokens also sees the new generation.
        sessionGeneration++
        writeTokens(accessToken, refreshToken, expiresIn, userId)
        sessionChanged()
    }

    /**
     * Stores a new session together with the server it belongs to ([serverUrl]; null: the saved
     * one stays) in one durable write. True when it reached storage; false when it did not, and
     * then nothing of it is kept (the earlier values are put back), so tokens of one server never
     * sit beside the address of another. Starts a new session generation once it is stored.
     */
    @Synchronized
    fun saveSession(serverUrl: String?, accessToken: String, refreshToken: String?, expiresIn: Int, userId: String): Boolean {
        // What is stored now, to put back if the write fails. Read without the reset of an unreadable
        // store: the store is about to hold a new session, and a value that cannot be read is taken
        // as absent (it is not put back).
        val before = listOf(KEY_SERVER_URL, KEY_ACCESS_TOKEN, KEY_REFRESH_TOKEN, KEY_USER_ID).associateWith { k ->
            peek { prefs.getString(k, null) }
        }
        val expiresBefore = peek { prefs.getLong(KEY_EXPIRES_AT, 0L) } ?: 0L
        val expiresAt = System.currentTimeMillis() + expiresIn * 1000L
        val written = try {
            prefs.edit()
                .apply { if (serverUrl != null) putString(KEY_SERVER_URL, serverUrl) }
                .putString(KEY_ACCESS_TOKEN, accessToken)
                .apply { if (refreshToken != null) putString(KEY_REFRESH_TOKEN, refreshToken) else remove(KEY_REFRESH_TOKEN) }
                .putLong(KEY_EXPIRES_AT, expiresAt)
                .putString(KEY_USER_ID, userId)
                .commit()
        } catch (e: RuntimeException) {
            false
        } catch (e: GeneralSecurityException) {
            false
        } catch (e: IOException) {
            false
        }
        if (!written) {
            logger.warning("Failed to persist the session; nothing of it is kept")
            try {
                prefs.edit().apply {
                    before.forEach { (k, v) -> if (v != null) putString(k, v) else remove(k) }
                    if (expiresBefore != 0L) putLong(KEY_EXPIRES_AT, expiresBefore) else remove(KEY_EXPIRES_AT)
                }.commit()
            } catch (_: RuntimeException) {
            } catch (_: GeneralSecurityException) {
            } catch (_: IOException) {
            }
            return false
        }
        // A new session only once it is stored: a write that did not land leaves the running one
        // (and work begun under it) as it was.
        sessionGeneration++
        sessionChanged()
        return true
    }

    /**
     * Stores rotated tokens only if the stored refresh token is still
     * [expectedRefreshToken], i.e. the session was neither logged out nor
     * replaced while the refresh was in flight. Keeps the session generation.
     *
     * @return true if the tokens were written, false if nothing was written.
     */
    @Synchronized
    fun saveTokensIfRefreshTokenIs(
        expectedRefreshToken: String,
        accessToken: String,
        refreshToken: String?,
        expiresIn: Int,
        userId: String
    ): Boolean {
        if (getRefreshToken() != expectedRefreshToken) return false
        writeTokens(accessToken, refreshToken, expiresIn, userId)
        return true
    }

    private fun writeTokens(
        accessToken: String,
        refreshToken: String?,
        expiresIn: Int,
        userId: String
    ) {
        val expiresAt = System.currentTimeMillis() + expiresIn * 1000L
        val success = prefs.edit()
            .putString(KEY_ACCESS_TOKEN, accessToken)
            .apply {
                if (refreshToken != null) putString(KEY_REFRESH_TOKEN, refreshToken)
                else remove(KEY_REFRESH_TOKEN)
            }
            .putLong(KEY_EXPIRES_AT, expiresAt)
            .putString(KEY_USER_ID, userId)
            .commit()
        if (!success) {
            logger.warning("Failed to persist tokens to storage")
        }
    }

    fun getAccessToken(): String? = readOr(null) { prefs.getString(KEY_ACCESS_TOKEN, null) }

    fun getRefreshToken(): String? {
        val token = readOr(null) { prefs.getString(KEY_REFRESH_TOKEN, null) }
        return if (token.isNullOrEmpty()) null else token
    }

    fun getUserId(): String? = readOr(null) { prefs.getString(KEY_USER_ID, null) }

    fun getServerUrl(): String? = readOr(null) { prefs.getString(KEY_SERVER_URL, null) }

    @Synchronized
    fun saveServerUrl(url: String) {
        sessionGeneration++
        val success = prefs.edit()
            .putString(KEY_SERVER_URL, url)
            .commit()
        if (!success) {
            logger.warning("Failed to persist server URL to storage")
        }
    }

    /** Removes the saved server address (back to "none saved"). Starts a new session generation. */
    @Synchronized
    fun clearServerUrl() {
        sessionGeneration++
        val success = prefs.edit().remove(KEY_SERVER_URL).commit()
        if (!success) {
            logger.warning("Failed to clear server URL from storage")
        }
    }

    /** Epoch millis at which the stored access token expires, or 0 when none is stored. */
    fun getAccessTokenExpiresAtMillis(): Long = readOr(0L) { prefs.getLong(KEY_EXPIRES_AT, 0L) }

    fun isAccessTokenExpired(): Boolean {
        val expiresAt = getAccessTokenExpiresAtMillis()
        return System.currentTimeMillis() >= expiresAt
    }

    /**
     * Removes the session tokens (logout). Starts a new session generation. False when the
     * removal did not reach storage (the tokens may still be on disk).
     */
    @Synchronized
    fun clear(): Boolean {
        sessionGeneration++
        return removeTokens()
    }

    /**
     * Removes the session tokens only if the stored refresh token is still
     * [expectedRefreshToken] (null meaning "none stored"), so a rejected refresh
     * of an old session never wipes a newer login.
     *
     * @return true if the tokens were removed (or already absent as expected).
     */
    @Synchronized
    fun clearIfRefreshTokenIs(expectedRefreshToken: String?): Boolean {
        if (getRefreshToken() != expectedRefreshToken) return false
        sessionGeneration++
        removeTokens()
        return true
    }

    /**
     * Removes the session tokens only if the session generation is still
     * [expectedGeneration] (refresh rotations keep it), so a logout never
     * wipes a newer login. Starts a new generation when it removes.
     *
     * @return true if the tokens were removed.
     */
    @Synchronized
    fun clearIfGeneration(expectedGeneration: Long): Boolean {
        if (sessionGeneration != expectedGeneration) return false
        sessionGeneration++
        removeTokens()
        return true
    }

    private fun removeTokens(): Boolean {
        // Only ending a stored session voids a pending move; clearing an empty store
        // (cleanup after a failed sign-in) keeps the move for the next start (Codex r4).
        if (prefs.contains(KEY_ACCESS_TOKEN) || prefs.contains(KEY_REFRESH_TOKEN)) sessionChanged()
        // Voice, a call and the microphone end before a stored session is removed.
        if (prefs.contains(KEY_ACCESS_TOKEN) || prefs.contains(KEY_REFRESH_TOKEN)) SessionEndHook.beforeSessionEnds()
        val success = prefs.edit()
            .remove(KEY_ACCESS_TOKEN)
            .remove(KEY_REFRESH_TOKEN)
            .remove(KEY_EXPIRES_AT)
            .remove(KEY_USER_ID)
            .commit()
        if (!success) {
            logger.warning("Failed to clear tokens from storage")
        }
        return success
    }
}
