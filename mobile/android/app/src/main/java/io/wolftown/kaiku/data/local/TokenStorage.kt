package io.wolftown.kaiku.data.local

import android.content.SharedPreferences
import io.wolftown.kaiku.data.session.SessionEndHook
import java.security.MessageDigest
import java.util.Base64
import java.util.logging.Logger
import javax.inject.Inject

/**
 * Persists the session tokens.
 *
 * What is stored is kept in memory as one [State] that is replaced as a whole, so a request does
 * not go through the Keystore and no reader sees half of a change. Every writer, and every read
 * that has to go to storage, runs under this instance's monitor; a value that is in memory is read
 * without it. Values that belong together (a token and the server it is for) are read with
 * [sessionNow].
 *
 * [getSessionGeneration] changes whenever a different session may start (login,
 * logout, server change) but not when a refresh rotates the current session's
 * tokens, and always together with the values. Callers capture it to detect that the session they
 * started from is gone.
 *
 * No storage failure leaves this class as an exception. A write that fails says so with false,
 * puts back what was stored (in its stored form, so also what cannot be read right now) and leaves
 * the state in memory alone, with two exceptions that memory has to be ahead of storage for:
 * - tokens the server has just rotated ([saveTokensIfRefreshTokenIs]): the old ones are spent, so
 *   the new ones are used and written again later ([saveOwed]);
 * - a sign-out ([clear]): the session is over for this process whatever the disk says. The removal
 *   is owed then: any later write carries it out, and so does the next start. The tokens that are
 *   still on the disk are not forgotten either ([takeUnremoved]).
 *
 * A read that fails deletes nothing, except when the stored value itself is damaged
 * ([saysDataIsGone]), found so twice in a row: then the session is reset like at a logout
 * (new session generation), the read returns null, and
 * [consumeStorageResetNotice] reports the reset once so the UI can ask the
 * person to sign in again. After any other failure (the Keystore is busy, broken or shows no key
 * right now) the read returns null and [sessionUnreadable] says that a session is stored all the
 * same. Nothing here waits; trying again later is the caller's part.
 */
class TokenStorage internal constructor(
    private val prefs: SharedPreferences,
    /**
     * Plain (unencrypted) preferences holding the reset notice and the note of an owed removal, so
     * they outlive the process and a damaged secure store. Null keeps them in memory only.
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

        /** Key in the notice store: which stored session (its [fingerprint]) still has to be removed. */
        private const val KEY_REMOVAL_OWED = "session_removal_owed"
        private val logger = Logger.getLogger("TokenStorage")

        private val NO_SESSION: Map<String, Any?> =
            mapOf(KEY_ACCESS_TOKEN to null, KEY_REFRESH_TOKEN to null, KEY_EXPIRES_AT to 0L, KEY_USER_ID to null)
    }

    /**
     * What is known to be stored: a key that is missing in [values] was not read yet (or cannot be
     * read), a null value means that nothing is stored for it. Never changed, only replaced, with
     * the monitor held.
     */
    private class State(val generation: Long, val values: Map<String, Any?>)

    @Volatile
    private var state = State(0L, emptyMap())

    /** The tokens in memory are newer than the stored ones (a write after a refresh failed). Guarded by the monitor. */
    private var savePending = false

    /** A signed-out session is still on the disk. Guarded by the monitor. */
    private var removalPending = false

    /** The session whose removal failed, for whoever has to end it at the server. Guarded by the monitor. */
    private var unremoved: StoredSession? = null

    /** The note of an earlier process was looked at. Guarded by the monitor. */
    private var owedNoteRead = false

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

    // -- Reading ----------------------------------------------------------------------------------

    /** The value of [key] from memory, else from storage; [fallback] while it cannot be read. */
    private fun <T> valueOf(key: String, fallback: T): T {
        val seen = state.values
        @Suppress("UNCHECKED_CAST")
        if (key in seen) return seen[key] as T
        return synchronized(this) {
            load()
            @Suppress("UNCHECKED_CAST")
            if (key in state.values) state.values[key] as T else fallback
        }
    }

    private fun readStored(key: String): Any? =
        if (key == KEY_EXPIRES_AT) prefs.getLong(key, 0L) else prefs.getString(key, null)

    /**
     * Reads what is not in memory yet; what cannot be read stays missing there. A value that says
     * twice in a row that it is damaged resets the session. With the monitor held.
     */
    private fun load() {
        removeOwed()
        val read = HashMap(state.values)
        val damaged = mutableListOf<String>()
        var other: Exception? = null
        for (key in STORED_KEYS) {
            if (key in read) continue
            var failed: Exception? = null
            for (look in 1..2) {
                failed = try {
                    read[key] = readStored(key)
                    null
                } catch (e: Exception) {
                    e
                }
                if (failed == null || !saysDataIsGone(failed)) break
            }
            if (failed != null) if (saysDataIsGone(failed)) damaged += key else other = failed
        }
        if (damaged.isNotEmpty()) return reset(read, damaged)
        // Type only: the message could describe stored data.
        if (other != null) logger.warning("Secure storage cannot be read now (${other.javaClass.simpleName}); nothing is changed")
        state = State(state.generation, read)
    }

    /** Stored data is [damaged] for good: the session goes; the server address only if it is damaged itself. */
    private fun reset(read: Map<String, Any?>, damaged: List<String>) {
        logger.warning("Secure storage damaged, resetting session data")
        val serverUrl = if (KEY_SERVER_URL in damaged) mapOf(KEY_SERVER_URL to null) else read.filterKeys { it == KEY_SERVER_URL }
        // First in memory: what ends with the session may ask for it.
        state = State(state.generation + 1, NO_SESSION + serverUrl)
        // The session is removed: what belongs to it ends first.
        SessionEndHook.beforeSessionEnds()
        val cleared = remove(NO_SESSION.keys + damaged)
        if (!cleared) logger.warning("Failed to reset secure storage")
        setNoticePending(true)
    }

    /**
     * True while something of the session or its server address is stored but cannot be read right
     * now. Its getters answer null then, which does not mean "none stored": nobody may take the
     * phone as signed out, or store another address, on that.
     */
    fun sessionUnreadable(): Boolean {
        if (state.values.keys.containsAll(STORED_KEYS)) return false
        return synchronized(this) {
            load()
            !state.values.keys.containsAll(STORED_KEYS)
        }
    }

    /** Changes on login, logout and server change; unchanged by a refresh rotation. */
    fun getSessionGeneration(): Long = state.generation

    fun getAccessToken(): String? = valueOf(KEY_ACCESS_TOKEN, null)

    fun getRefreshToken(): String? = valueOf<String?>(KEY_REFRESH_TOKEN, null)?.ifEmpty { null }

    fun getUserId(): String? = valueOf(KEY_USER_ID, null)

    fun getServerUrl(): String? = valueOf(KEY_SERVER_URL, null)

    /** Epoch millis at which the stored access token expires, or 0 when none is stored. */
    fun getAccessTokenExpiresAtMillis(): Long = valueOf(KEY_EXPIRES_AT, 0L)

    fun isAccessTokenExpired(): Boolean {
        val expiresAt = getAccessTokenExpiresAtMillis()
        return System.currentTimeMillis() >= expiresAt
    }

    // -- Writing (each with the monitor held) -------------------------------------------------------

    /** The stored values in the form they are stored in; null when that cannot be told. */
    private fun storedForm(): Map<String, Any?>? = try {
        ((prefs as? StoredForm)?.storedForm() ?: prefs.all).filterKeys(STORED_KEYS::contains)
    } catch (_: Exception) {
        null
    }

    /**
     * One durable write; false when it did not reach storage. Preferences keep in memory what they
     * could not write, so what was stored before is put back then, in its stored form: that needs
     * no key and brings back also what cannot be read now. A write that fails before anything was
     * handed over (a value could not be encrypted) has changed nothing.
     */
    private fun write(change: SharedPreferences.Editor.() -> Unit): Boolean {
        removeOwed()
        val before = storedForm()
        val editor = try {
            prefs.edit().apply(change)
        } catch (e: Exception) {
            logger.warning("Nothing written to secure storage (${e.javaClass.simpleName})")
            return false
        }
        val written = try {
            editor.commit()
        } catch (e: Exception) {
            logger.warning("Write to secure storage failed (${e.javaClass.simpleName})")
            false
        }
        if (!written && before != null) putBack(before)
        return written
    }

    private fun putBack(before: Map<String, Any?>) {
        try {
            val stored = prefs as? StoredForm
            if (stored != null) {
                stored.putStoredForm(before, STORED_KEYS)
                return
            }
            prefs.edit().apply {
                for (key in STORED_KEYS) when (val v = before[key]) {
                    is String -> putString(key, v)
                    is Long -> putLong(key, v)
                    else -> remove(key)
                }
            }.commit()
        } catch (e: Exception) {
            logger.warning("Earlier values not put back (${e.javaClass.simpleName})")
        }
    }

    /** Removes [keys]; needs no key of the Keystore. False when it did not reach storage (any later write then carries it out). */
    private fun remove(keys: Collection<String>): Boolean = try {
        prefs.edit().apply { keys.forEach { remove(it) } }.commit()
    } catch (e: Exception) {
        logger.warning("Removal from secure storage failed (${e.javaClass.simpleName})")
        false
    }

    private fun SharedPreferences.Editor.putSession(accessToken: String?, refreshToken: String?, expiresAt: Long, userId: String?) {
        putString(KEY_ACCESS_TOKEN, accessToken)
        if (refreshToken != null) putString(KEY_REFRESH_TOKEN, refreshToken) else remove(KEY_REFRESH_TOKEN)
        putLong(KEY_EXPIRES_AT, expiresAt)
        putString(KEY_USER_ID, userId)
    }

    private fun sessionValues(accessToken: String?, refreshToken: String?, expiresAt: Long, userId: String?): Map<String, Any?> =
        mapOf(KEY_ACCESS_TOKEN to accessToken, KEY_REFRESH_TOKEN to refreshToken, KEY_EXPIRES_AT to expiresAt, KEY_USER_ID to userId)

    /**
     * Stores a new session together with the server it belongs to ([serverUrl]; null: the saved
     * one stays) in one durable write. True when it reached storage; false when it did not, and
     * then nothing of it is kept and what was stored stays, so tokens of one server never
     * sit beside the address of another. Starts a new session generation once it is stored.
     */
    @Synchronized
    fun saveSession(serverUrl: String?, accessToken: String, refreshToken: String?, expiresIn: Int, userId: String): Boolean {
        val expiresAt = System.currentTimeMillis() + expiresIn * 1000L
        val written = write {
            if (serverUrl != null) putString(KEY_SERVER_URL, serverUrl)
            putSession(accessToken, refreshToken, expiresAt, userId)
        }
        if (!written) {
            logger.warning("Failed to persist the session; nothing of it is kept")
            return false
        }
        // A new session only once it is stored: a write that did not land leaves the running one
        // (and work begun under it) as it was.
        state = State(
            state.generation + 1,
            state.values + sessionValues(accessToken, refreshToken, expiresAt, userId) +
                if (serverUrl != null) mapOf(KEY_SERVER_URL to serverUrl) else emptyMap(),
        )
        savePending = false
        unremoved = null
        removalDone()
        sessionChanged()
        return true
    }

    /**
     * Stores rotated tokens only if the stored refresh token is still
     * [expectedRefreshToken], i.e. the session was neither logged out nor
     * replaced while the refresh was in flight. Keeps the session generation.
     *
     * The server has spent the old tokens by now. When the write fails, the new ones are used all
     * the same, from memory, and are written by the next [saveOwed]; only an app that ends before
     * that starts with the old ones again.
     *
     * @return true if the tokens were taken, false if the session is not the expected one any more.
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
        val expiresAt = System.currentTimeMillis() + expiresIn * 1000L
        savePending = !write { putSession(accessToken, refreshToken, expiresAt, userId) }
        state = State(state.generation, state.values + sessionValues(accessToken, refreshToken, expiresAt, userId))
        if (savePending) logger.warning("Rotated tokens not persisted yet")
        return true
    }

    /** Writes rotated tokens that did not reach storage yet; nothing to do otherwise. False while they still do not. */
    @Synchronized
    fun saveOwed(): Boolean {
        if (!savePending) return true
        val v = state.values
        savePending = !write {
            putSession(v[KEY_ACCESS_TOKEN] as String?, v[KEY_REFRESH_TOKEN] as String?, v[KEY_EXPIRES_AT] as Long, v[KEY_USER_ID] as String?)
        }
        return !savePending
    }

    /** Saves the server address. Starts a new session generation. False when it did not reach storage: nothing changed then. */
    @Synchronized
    fun saveServerUrl(url: String): Boolean {
        if (!write { putString(KEY_SERVER_URL, url) }) {
            logger.warning("Failed to persist server URL to storage")
            return false
        }
        state = State(state.generation + 1, state.values + (KEY_SERVER_URL to url))
        // The whole file was written, with what an earlier sign-out could not take out of it.
        removalDone()
        return true
    }

    /** Removes the saved server address (back to "none saved"). As [saveServerUrl]. */
    @Synchronized
    fun clearServerUrl(): Boolean {
        if (!write { remove(KEY_SERVER_URL) }) {
            logger.warning("Failed to clear server URL from storage")
            return false
        }
        state = State(state.generation + 1, state.values + (KEY_SERVER_URL to null))
        removalDone()
        return true
    }

    /**
     * Removes the session tokens (logout). Starts a new session generation. False when the
     * removal did not reach storage: the session is over in this process, its tokens are still on
     * the disk, and the removal is owed (see the class).
     */
    @Synchronized
    fun clear(): Boolean = removeTokens()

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
        // "None stored" must be known, not merely unreadable right now.
        if (expectedRefreshToken == null && sessionUnreadable()) return false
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
        if (state.generation != expectedGeneration) return false
        removeTokens()
        return true
    }

    private fun removeTokens(): Boolean {
        val before = storedForm()
        val stored = prefs.contains(KEY_ACCESS_TOKEN) || prefs.contains(KEY_REFRESH_TOKEN)
        if (stored) {
            // Only ending a stored session voids a pending move; clearing an empty store
            // (cleanup after a failed sign-in) keeps the move for the next start (Codex r4).
            sessionChanged()
            // Voice, a call and the microphone end before a stored session is removed.
            SessionEndHook.beforeSessionEnds()
        }
        val ending = state
        val removed = remove(NO_SESSION.keys)
        // Values and generation together, after the removal: nobody sees the new generation with the old tokens.
        state = State(ending.generation + 1, ending.values + NO_SESSION)
        savePending = false
        if (removed) {
            removalDone()
        } else {
            logger.warning("Failed to clear tokens from storage")
            if (stored) {
                unremoved = sessionOf(ending)
                removalPending = true
                before?.let(::fingerprint)?.let { noticeStore?.edit()?.putString(KEY_REMOVAL_OWED, it)?.commit() }
            }
        }
        return removed
    }

    // -- A removal that did not reach storage -------------------------------------------------------

    private fun sessionOf(s: State): StoredSession? {
        val access = s.values[KEY_ACCESS_TOKEN] as String?
        val refresh = s.values[KEY_REFRESH_TOKEN] as String?
        if (access == null && refresh == null) return null
        return StoredSession(s.generation, s.values[KEY_SERVER_URL] as String?, access, refresh)
    }

    /** True while a signed-out session is still on the disk. */
    @Synchronized
    fun removalOwed(): Boolean = removalPending

    /**
     * The session that was ended here while its tokens could not be taken off the disk (now or at
     * the end of an earlier process), once, for whoever ends it at the server; null: there is none.
     */
    @Synchronized
    fun takeUnremoved(): StoredSession? = unremoved.also { unremoved = null }

    private fun removalDone() {
        removalPending = false
        if (noticeStore?.contains(KEY_REMOVAL_OWED) == true) noticeStore.edit().remove(KEY_REMOVAL_OWED).commit()
    }

    /** Names the stored session without its key: the note about an owed removal never meets a later session. */
    private fun fingerprint(stored: Map<String, Any?>): String {
        val text = listOf(KEY_ACCESS_TOKEN, KEY_REFRESH_TOKEN).joinToString("\n") { stored[it]?.toString().orEmpty() }
        return Base64.getEncoder().encodeToString(MessageDigest.getInstance("SHA-256").digest(text.toByteArray(Charsets.UTF_8)))
    }

    /** Once per process, before the first read or write: an earlier process signed out and could not remove the session. */
    private fun removeOwed() {
        if (owedNoteRead) return
        owedNoteRead = true
        val note = noticeStore?.getString(KEY_REMOVAL_OWED, null) ?: return
        val stored = storedForm() ?: return
        if (note != fingerprint(stored)) return removalDone()
        val left = HashMap<String, Any?>()
        for (key in STORED_KEYS) {
            try {
                left[key] = readStored(key)
            } catch (_: Exception) {
                // Only its end at the server needs it.
            }
        }
        unremoved = sessionOf(State(state.generation, left))
        state = State(state.generation, state.values + NO_SESSION)
        if (remove(NO_SESSION.keys)) removalDone() else removalPending = true
    }
}

/** The tokens of one session with the server they belong to, all of one [generation]. */
class StoredSession(val generation: Long, val serverUrl: String?, val accessToken: String?, val refreshToken: String?) {
    // Never print the tokens.
    override fun toString(): String = "StoredSession(generation=$generation)"
}

/**
 * The stored session as it was at one moment. The generation changes together with the values, so
 * the same generation before and after the reads means that no other session came in between (a
 * refresh may have rotated the tokens of this one).
 */
fun TokenStorage.sessionNow(): StoredSession {
    while (true) {
        val generation = getSessionGeneration()
        val now = StoredSession(generation, getServerUrl(), getAccessToken(), getRefreshToken())
        if (getSessionGeneration() == generation) return now
    }
}
