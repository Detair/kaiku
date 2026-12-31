package io.wolftown.kaiku.data.local

import io.wolftown.kaiku.testutil.InMemorySharedPreferences
import io.wolftown.kaiku.testutil.ThrowingReadPreferences
import org.junit.After
import org.junit.Assert.*
import org.junit.Before
import org.junit.Test

class TokenStorageTest {

    private lateinit var storage: TokenStorage

    @Before
    fun setUp() {
        storage = TokenStorage(InMemorySharedPreferences())
        storage.saveTokens("access-1", "refresh-1", 900, "user-1")
    }

    /** Storage of a new process over [prefs], which hold a session: nothing of it is in memory yet. */
    private fun restarted(prefs: android.content.SharedPreferences, notice: android.content.SharedPreferences? = null): TokenStorage {
        TokenStorage(prefs).saveTokens("access-1", "refresh-1", 900, "user-1")
        return TokenStorage(prefs, notice, pause = {})
    }

    @After
    fun removeHook() {
        io.wolftown.kaiku.data.session.SessionEndHook.install()
    }

    @Test
    fun `the session end hook runs before the stored session is removed`() {
        val seen = mutableListOf<String?>()
        io.wolftown.kaiku.data.session.SessionEndHook.install({ seen += storage.getRefreshToken() })

        storage.clearIfRefreshTokenIs("refresh-1")

        // It saw the session still stored: the account state is cleared after it.
        assertEquals(listOf<String?>("refresh-1"), seen)
        assertNull(storage.getRefreshToken())
    }

    @Test
    fun `a failing session end hook does not stop the sign-out`() {
        io.wolftown.kaiku.data.session.SessionEndHook.install({ throw IllegalStateException("boom") })

        storage.clear()

        assertNull(storage.getAccessToken())
        assertNull(storage.getRefreshToken())
    }

    @Test
    fun `a failing part of the session end hook does not skip the next part`() {
        var callPartRan = false
        io.wolftown.kaiku.data.session.SessionEndHook.install(
            { throw IllegalStateException("voice teardown failed") },
            { callPartRan = true },
        )
        storage.clear()
        assertTrue(callPartRan)
    }

    @Test
    fun `storing a new session over a stored one runs the session end hook first`() {
        val seen = mutableListOf<String?>()
        io.wolftown.kaiku.data.session.SessionEndHook.install({ seen += storage.getRefreshToken() })
        storage.saveTokens("access-2", "refresh-2", 900, "user-1")
        assertEquals(listOf<String?>("refresh-1"), seen)
    }

    @Test
    fun `the reset of an unreadable store runs the session end hook`() {
        val prefs = ThrowingReadPreferences(InMemorySharedPreferences())
        val damaged = restarted(prefs)
        var runs = 0
        io.wolftown.kaiku.data.session.SessionEndHook.install({ runs++ })
        prefs.failure = ThrowingReadPreferences.decryptFailure()
        damaged.getAccessToken()
        prefs.failure = null
        assertEquals(1, runs)
    }

    @Test
    fun `the session end hook does not run without a stored session`() {
        storage.clear()
        var runs = 0
        io.wolftown.kaiku.data.session.SessionEndHook.install({ runs++ })

        storage.clear()
        storage.clearIfGeneration(storage.getSessionGeneration())

        assertEquals(0, runs)
    }

    @Test
    fun `conditional save writes nothing when stored refresh token changed`() {
        storage.saveTokens("access-2", "refresh-2", 900, "user-2")
        val expiresAtBefore = storage.getAccessTokenExpiresAtMillis()

        val saved = storage.saveTokensIfRefreshTokenIs(
            expectedRefreshToken = "refresh-1",
            accessToken = "rotated-access",
            refreshToken = "rotated-refresh",
            expiresIn = 3600,
            userId = "user-1"
        )

        assertFalse(saved)
        assertEquals("access-2", storage.getAccessToken())
        assertEquals("refresh-2", storage.getRefreshToken())
        assertEquals("user-2", storage.getUserId())
        assertEquals(expiresAtBefore, storage.getAccessTokenExpiresAtMillis())
    }

    @Test
    fun `a session and its address are kept together or not at all`() {
        val prefs = InMemorySharedPreferences()
        val store = TokenStorage(prefs)
        store.saveServerUrl("https://old.example.com")
        prefs.failingCommits = 1

        assertFalse(store.saveSession("https://new.example.com", "access-2", "refresh-2", 900, "user-2"))
        assertEquals("https://old.example.com", store.getServerUrl())
        assertNull(store.getAccessToken())
        assertNull(store.getUserId())

        assertTrue(store.saveSession("https://new.example.com", "access-2", "refresh-2", 900, "user-2"))
        assertEquals("https://new.example.com", store.getServerUrl())
        assertEquals("access-2", store.getAccessToken())
        assertEquals("user-2", store.getUserId())
    }

    /** A session write that did not land starts no new session: work begun under the running one still counts. */
    @Test
    fun `a session write that fails keeps the session generation`() {
        val prefs = InMemorySharedPreferences()
        val store = TokenStorage(prefs)
        store.saveTokens("access-1", "refresh-1", 900, "user-1")
        val generation = store.getSessionGeneration()
        prefs.failingCommits = 1

        assertFalse(store.saveSession(null, "access-2", "refresh-2", 900, "user-1"))
        assertEquals(generation, store.getSessionGeneration())
        assertEquals("access-1", store.getAccessToken())

        assertTrue(store.saveSession(null, "access-2", "refresh-2", 900, "user-1"))
        assertTrue(store.getSessionGeneration() > generation)
    }

    /**
     * A device sign-in over a store whose old values cannot be read: the new session is stored, and
     * no "sign in again" notice is left behind for a session that was just made.
     */
    @Test
    fun `a session stored over unreadable old values leaves no sign-in-again notice`() {
        val prefs = ThrowingReadPreferences(InMemorySharedPreferences())
        val store = TokenStorage(prefs)
        store.saveTokens("access-1", "refresh-1", 900, "user-1")
        prefs.failure = ThrowingReadPreferences.decryptFailure()
        prefs.failures = 5 // the old values; reads work again afterwards

        assertTrue(store.saveSession("https://chat.example.com", "access-2", "refresh-2", 900, "user-2"))

        prefs.failure = null
        assertEquals("access-2", store.getAccessToken())
        assertEquals("user-2", store.getUserId())
        assertFalse(store.consumeStorageResetNotice())
    }

    /** A value that cannot be encrypted (the key store fails) makes the write fail, not the app. */
    @Test
    fun `a session that cannot be encrypted is not stored and nothing escapes`() {
        val backing = InMemorySharedPreferences()
        var failEncrypt = false
        val prefs = object : android.content.SharedPreferences by backing {
            override fun edit(): android.content.SharedPreferences.Editor {
                val e = backing.edit()
                return object : android.content.SharedPreferences.Editor by e {
                    override fun putString(key: String?, value: String?): android.content.SharedPreferences.Editor {
                        if (failEncrypt) throw java.security.GeneralSecurityException("key store")
                        e.putString(key, value); return this
                    }
                    override fun putLong(key: String?, value: Long): android.content.SharedPreferences.Editor {
                        if (failEncrypt) throw java.io.IOException("key store")
                        e.putLong(key, value); return this
                    }
                    override fun remove(key: String?): android.content.SharedPreferences.Editor { e.remove(key); return this }
                }
            }
        }
        val store = TokenStorage(prefs)
        store.saveTokens("access-1", "refresh-1", 900, "user-1")
        val generation = store.getSessionGeneration()
        failEncrypt = true

        assertFalse(store.saveSession("https://chat.example.com", "access-2", "refresh-2", 900, "user-2"))

        failEncrypt = false
        assertEquals("access-1", store.getAccessToken())
        assertEquals(generation, store.getSessionGeneration())
    }

    /**
     * Preferences whose next editors fail as scripted: [failures] holds, per editor opened from now
     * on, what its first write throws (null: it works); [commitFails] makes those editors' commit
     * report false instead.
     */
    private class ScriptedPreferences(private val backing: InMemorySharedPreferences = InMemorySharedPreferences()) :
        android.content.SharedPreferences by backing {
        val failures = ArrayDeque<Throwable?>()
        override fun edit(): android.content.SharedPreferences.Editor {
            val e = backing.edit()
            val fail = failures.removeFirstOrNull()
            return object : android.content.SharedPreferences.Editor by e {
                private fun check() { fail?.let { throw it } }
                override fun putString(key: String?, value: String?) = apply { check(); e.putString(key, value) }
                override fun putLong(key: String?, value: Long) = apply { check(); e.putLong(key, value) }
                override fun remove(key: String?) = apply { e.remove(key) }
                override fun commit(): Boolean = e.commit()
            }
        }
    }

    /** A key store failure of the I/O kind at the first write makes the write fail, not the app. */
    @Test
    fun `a session write failing with an io error is not stored and nothing escapes`() {
        val prefs = ScriptedPreferences()
        val store = TokenStorage(prefs)
        store.saveTokens("access-1", "refresh-1", 900, "user-1")
        prefs.failures += java.io.IOException("key store")

        assertFalse(store.saveSession("https://chat.example.com", "access-2", "refresh-2", 900, "user-2"))
        assertEquals("access-1", store.getAccessToken())
    }

    /** The write fails, and so does putting the old values back (either kind of key store failure): still only false. */
    @Test
    fun `a failing write-back after a failed session write lets nothing escape`() {
        for (backFailure in listOf<Throwable>(java.io.IOException("key store"), java.security.GeneralSecurityException("key store"))) {
            val prefs = ScriptedPreferences()
            val store = TokenStorage(prefs)
            store.saveTokens("access-1", "refresh-1", 900, "user-1")
            prefs.failures += java.security.GeneralSecurityException("key store") // the write
            prefs.failures += backFailure // the write-back

            assertFalse(store.saveSession("https://chat.example.com", "access-2", "refresh-2", 900, "user-2"))
        }
    }

    @Test
    fun `conditional save writes nothing after clear`() {
        storage.clear()

        val saved = storage.saveTokensIfRefreshTokenIs("refresh-1", "rotated-access", "rotated-refresh", 900, "user-1")

        assertFalse(saved)
        assertNull(storage.getAccessToken())
        assertNull(storage.getRefreshToken())
    }

    @Test
    fun `conditional save rotates tokens and keeps the session generation`() {
        val generation = storage.getSessionGeneration()

        val saved = storage.saveTokensIfRefreshTokenIs("refresh-1", "rotated-access", "rotated-refresh", 900, "user-1")

        assertTrue(saved)
        assertEquals("rotated-access", storage.getAccessToken())
        assertEquals("rotated-refresh", storage.getRefreshToken())
        assertEquals(generation, storage.getSessionGeneration())
    }

    @Test
    fun `login logout and server change start a new session generation`() {
        val g0 = storage.getSessionGeneration()
        storage.saveTokens("access-2", "refresh-2", 900, "user-2")
        val g1 = storage.getSessionGeneration()
        storage.clear()
        val g2 = storage.getSessionGeneration()
        storage.saveServerUrl("https://other.example.com")
        val g3 = storage.getSessionGeneration()

        assertNotEquals(g0, g1)
        assertNotEquals(g1, g2)
        assertNotEquals(g2, g3)
    }

    @Test
    fun `conditional clear leaves a newer login untouched`() {
        storage.saveTokens("access-2", "refresh-2", 900, "user-2")

        assertFalse(storage.clearIfRefreshTokenIs("refresh-1"))
        assertEquals("refresh-2", storage.getRefreshToken())
        assertEquals("access-2", storage.getAccessToken())
    }

    @Test
    fun `conditional clear removes the matching session`() {
        assertTrue(storage.clearIfRefreshTokenIs("refresh-1"))
        assertNull(storage.getAccessToken())
        assertNull(storage.getRefreshToken())
        assertNull(storage.getUserId())
    }

    @Test
    fun `read failure resets storage and reports once`() {
        val prefs = ThrowingReadPreferences(InMemorySharedPreferences())
        val damaged = restarted(prefs)
        val generation = damaged.getSessionGeneration()
        assertFalse(damaged.consumeStorageResetNotice())

        prefs.failure = ThrowingReadPreferences.decryptFailure()
        assertNull(damaged.getAccessToken())
        prefs.failure = null

        assertNull(damaged.getAccessToken())
        assertNull(damaged.getRefreshToken())
        assertNotEquals(generation, damaged.getSessionGeneration())
        assertTrue(damaged.consumeStorageResetNotice())
        assertFalse(damaged.consumeStorageResetNotice())
    }

    /** The Keystore is busy or broken right now: whatever it throws, the session stays, and is read once it can be. */
    @Test
    fun `a read that fails without the data being gone deletes nothing`() {
        for (failure in listOf(
            SecurityException("test"), java.io.IOException("test"), java.security.ProviderException("test"),
            java.security.GeneralSecurityException("test"), java.security.InvalidKeyException("test"),
        )) {
            val prefs = ThrowingReadPreferences(InMemorySharedPreferences())
            val s = restarted(prefs)
            val generation = s.getSessionGeneration()

            prefs.failure = failure
            assertNull(s.getRefreshToken())
            assertNull(s.getUserId())
            assertTrue(s.sessionUnreadable())
            // "None stored" is not known, so nothing is cleared on it.
            assertFalse(s.clearIfRefreshTokenIs(null))
            prefs.failure = null

            assertFalse(s.sessionUnreadable())
            assertEquals("refresh-1", s.getRefreshToken())
            assertEquals("user-1", s.getUserId())
            assertEquals(generation, s.getSessionGeneration())
            assertFalse(s.consumeStorageResetNotice())
        }
    }

    @Test
    fun `one failure of another kind among the tries keeps the data`() {
        val prefs = ThrowingReadPreferences(InMemorySharedPreferences())
        TokenStorage(prefs).saveTokens("access-1", "refresh-1", 900, "user-1")
        var tries = 0
        val s = TokenStorage(prefs, null, pause = { if (++tries == 2) prefs.failure = java.security.ProviderException("busy") })
        prefs.failure = ThrowingReadPreferences.decryptFailure()
        assertNull(s.getAccessToken())
        prefs.failure = null
        assertEquals("access-1", s.getAccessToken())
    }

    @Test
    fun `values are read from storage once and follow every write`() {
        val prefs = ThrowingReadPreferences(InMemorySharedPreferences())
        val s = restarted(prefs)
        assertEquals("access-1", s.getAccessToken())
        assertEquals("refresh-1", s.getRefreshToken())
        // From here on nothing can be read any more, and nothing has to be.
        prefs.failure = java.security.ProviderException("busy")
        assertEquals("access-1", s.getAccessToken())
        assertTrue(s.saveTokensIfRefreshTokenIs("refresh-1", "access-2", "refresh-2", 900, "user-1"))
        assertEquals("access-2", s.getAccessToken())
        s.clear()
        assertNull(s.getAccessToken())
        assertNull(s.getRefreshToken())
        assertNull(s.getUserId())
        assertFalse(s.sessionUnreadable())
    }

    @Test
    fun `conditional writers fail closed when the read fails`() {
        val prefs = ThrowingReadPreferences(InMemorySharedPreferences())
        val damaged = restarted(prefs)

        prefs.failure = ThrowingReadPreferences.decryptFailure()
        val saved = damaged.saveTokensIfRefreshTokenIs("refresh-1", "rotated", "rotated-r", 900, "user-1")
        prefs.failure = null

        assertFalse(saved)
        assertNull(damaged.getAccessToken())
    }

    @Test
    fun `read that succeeds on retry does not wipe a committing login`() {
        val inner = InMemorySharedPreferences()
        val prefs = ThrowingReadPreferences(inner)
        val s = restarted(prefs)
        prefs.failure = ThrowingReadPreferences.decryptFailure()
        prefs.failures = 1
        // The login commits (without moving the generation we captured) before the reset runs.
        prefs.onFailure = { inner.edit().putString("access_token", "fresh").commit() }

        assertEquals("fresh", s.getAccessToken())

        assertEquals("refresh-1", s.getRefreshToken())
        assertFalse(s.consumeStorageResetNotice())
    }

    @Test
    fun `reset is skipped when the session changed while the failure was pending`() {
        val prefs = ThrowingReadPreferences(InMemorySharedPreferences())
        val s = restarted(prefs)
        prefs.failure = ThrowingReadPreferences.decryptFailure()
        prefs.failures = 1
        prefs.onFailure = { s.saveTokens("new", "new-r", 900, "user-2") }

        assertNull(s.getAccessToken())

        assertEquals("new", s.getAccessToken())
        assertEquals("user-2", s.getUserId())
        assertFalse(s.consumeStorageResetNotice())
    }

    @Test
    fun `reset keeps the server address and clears pending sign-in state`() {
        val prefs = ThrowingReadPreferences(InMemorySharedPreferences())
        val s = TokenStorage(prefs)
        s.saveServerUrl("https://kaiku.example.com")
        s.saveTokens("a", "r", 900, "user-1")
        val next = TokenStorage(prefs, null, pause = {})

        prefs.failure = ThrowingReadPreferences.decryptFailure()
        prefs.failures = 3 // the failed read and its two retries; later reads work
        assertNull(next.getAccessToken())

        assertEquals("https://kaiku.example.com", next.getServerUrl())
        assertNull(next.getRefreshToken())
    }

    @Test
    fun `reset notice survives a new instance until consumed`() {
        val notice = InMemorySharedPreferences()
        val prefs = ThrowingReadPreferences(InMemorySharedPreferences())
        val first = restarted(prefs, notice)
        prefs.failure = ThrowingReadPreferences.decryptFailure()
        assertNull(first.getAccessToken())
        prefs.failure = null

        val afterRestart = TokenStorage(prefs, notice)
        assertTrue(afterRestart.consumeStorageResetNotice())
        assertFalse(TokenStorage(prefs, notice).consumeStorageResetNotice())
    }

    @Test
    fun `concurrent logouts and sign-ins never lose a session generation`() {
        val s = TokenStorage(InMemorySharedPreferences())
        val start = s.getSessionGeneration()
        val threads = 8
        val rounds = 2_000
        val pool = java.util.concurrent.Executors.newFixedThreadPool(threads)
        val go = java.util.concurrent.CountDownLatch(1)
        val done = (0 until threads).map { t ->
            pool.submit {
                go.await()
                repeat(rounds) { if (t % 2 == 0) s.clear() else s.saveTokens("a$it", "r$it", 900, "u") }
            }
        }
        go.countDown()
        done.forEach { it.get() }
        pool.shutdown()
        // Every clear and every sign-in starts exactly one new generation.
        assertEquals(start + threads * rounds, s.getSessionGeneration())
    }
}
