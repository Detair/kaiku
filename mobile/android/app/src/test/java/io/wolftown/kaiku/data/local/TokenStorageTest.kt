package io.wolftown.kaiku.data.local

import io.wolftown.kaiku.testutil.saveTokens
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
        return TokenStorage(prefs, notice)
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
     * on, what its first change throws (null: it works), and [thrown] what really was thrown.
     */
    private class ScriptedPreferences(val backing: InMemorySharedPreferences = InMemorySharedPreferences()) :
        android.content.SharedPreferences by backing {
        val failures = ArrayDeque<Throwable?>()
        val thrown = mutableListOf<Throwable>()
        override fun edit(): android.content.SharedPreferences.Editor {
            val e = backing.edit()
            val fail = failures.removeFirstOrNull()
            return object : android.content.SharedPreferences.Editor by e {
                private fun check() { fail?.let { thrown += it; throw it } }
                override fun putString(key: String?, value: String?) = apply { check(); e.putString(key, value) }
                override fun putLong(key: String?, value: Long) = apply { check(); e.putLong(key, value) }
                override fun remove(key: String?) = apply { check(); e.remove(key) }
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
            prefs.failures += null // the write gets as far as its commit,
            prefs.backing.failingCommits = 1 // which fails
            prefs.failures += backFailure // the write-back

            assertFalse(store.saveSession("https://chat.example.com", "access-2", "refresh-2", 900, "user-2"))
            assertEquals(listOf(backFailure), prefs.thrown)
            assertEquals("access-1", store.getAccessToken())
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
    fun `a damaged value that reads differently the second time keeps the data`() {
        val prefs = ThrowingReadPreferences(InMemorySharedPreferences())
        val s = restarted(prefs)
        prefs.failure = ThrowingReadPreferences.decryptFailure()
        prefs.onFailure = { prefs.failure = java.security.ProviderException("busy") }
        assertNull(s.getAccessToken())
        prefs.failure = null
        prefs.onFailure = null
        assertEquals("access-1", s.getAccessToken())
        assertFalse(s.consumeStorageResetNotice())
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
    fun `a sign-in on another thread waits for a failing read and then stands`() {
        val prefs = ThrowingReadPreferences(InMemorySharedPreferences())
        val s = restarted(prefs)
        prefs.failure = ThrowingReadPreferences.decryptFailure()
        var signIn: Thread? = null
        prefs.onFailure = {
            if (signIn == null) signIn = kotlin.concurrent.thread { s.saveTokens("new", "new-r", 900, "user-2") }
        }

        assertNull(s.getAccessToken())
        prefs.failure = null
        signIn!!.join(5_000)

        assertEquals("new", s.getAccessToken())
        assertEquals("user-2", s.getUserId())
    }

    @Test
    fun `reset keeps the server address and clears pending sign-in state`() {
        val prefs = ThrowingReadPreferences(InMemorySharedPreferences())
        val s = TokenStorage(prefs)
        s.saveServerUrl("https://kaiku.example.com")
        s.saveTokens("a", "r", 900, "user-1")
        val next = TokenStorage(prefs, null)

        prefs.failure = ThrowingReadPreferences.decryptFailure()
        prefs.failures = 2 // the access token, looked at twice; later reads work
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

    // -- Writes that fail ---------------------------------------------------------------------------

    /** The app's store (encrypted values over a plain file) with a Keystore that fails on demand. */
    private class Phone {
        val file = InMemorySharedPreferences()
        val notes = InMemorySharedPreferences()
        private val key = javax.crypto.spec.SecretKeySpec(ByteArray(32) { 7 }, "AES")
        var writeFailure: Exception? = null
        var readFailure: Exception? = null
        /** The stored form cannot be listed. */
        var formFailure: Exception? = null
        private val listed = object : android.content.SharedPreferences by file {
            override fun getAll(): MutableMap<String, *> = formFailure?.let { throw it } ?: file.all
        }
        private val cipher = AesGcmValueCipher({ writeFailure?.let { throw it }; key }, decryptKey = { readFailure?.let { throw it }; key })

        /** A new process. */
        fun start() = TokenStorage(KeystoreWrappedPreferences(listed, cipher), notes)

        fun keystoreFails(e: Exception?) {
            writeFailure = e
            readFailure = e
        }
    }

    private val keystoreFailures = listOf(
        java.security.ProviderException("busy"), java.security.GeneralSecurityException("busy"), StorageKeyMissingException(),
    )

    private fun signedInPhone() = Phone().apply {
        assertTrue(start().saveSession("https://a.example.com", "access-1", "refresh-1", 900, "user-1"))
    }

    private fun assertSessionOne(s: TokenStorage) {
        assertEquals("https://a.example.com", s.getServerUrl())
        assertEquals("access-1", s.getAccessToken())
        assertEquals("refresh-1", s.getRefreshToken())
        assertEquals("user-1", s.getUserId())
        assertTrue(s.getAccessTokenExpiresAtMillis() > 0)
    }

    @Test
    fun `a server address that cannot be written is reported and changes nothing`() {
        for (failure in keystoreFailures) {
            val phone = signedInPhone()
            val s = phone.start()
            assertSessionOne(s)
            val generation = s.getSessionGeneration()
            phone.keystoreFails(failure)
            assertFalse(s.saveServerUrl("https://b.example.com"))
            assertEquals(generation, s.getSessionGeneration())
            assertSessionOne(s)
            phone.keystoreFails(null)
            assertSessionOne(phone.start())
        }
        // The same for a full disk.
        val phone = signedInPhone()
        val s = phone.start()
        phone.file.failingCommits = 1
        assertFalse(s.saveServerUrl("https://b.example.com"))
        assertEquals(0L, s.getSessionGeneration())
        assertSessionOne(s)
        phone.file.failingCommits = 1
        assertFalse(s.clearServerUrl())
        assertSessionOne(s)
    }

    /** What cannot be read at that moment is not "nothing stored": a failed sign-in leaves it alone. */
    @Test
    fun `a failed session write never takes away what was only unreadable`() {
        for (failure in keystoreFailures) {
            val phone = signedInPhone()
            val s = phone.start()
            phone.keystoreFails(failure)
            assertFalse(s.saveSession("https://b.example.com", "access-2", "refresh-2", 900, "user-2"))
            assertTrue(s.sessionUnreadable())
            phone.keystoreFails(null)
            assertSessionOne(s)
            assertSessionOne(phone.start())
        }
        // Encrypting works, reading does not, and the disk is full.
        val phone = signedInPhone()
        val s = phone.start()
        phone.readFailure = java.security.ProviderException("busy")
        phone.file.failingCommits = 1
        assertFalse(s.saveSession("https://b.example.com", "access-2", "refresh-2", 900, "user-2"))
        phone.readFailure = null
        assertSessionOne(s)
        assertSessionOne(phone.start())
    }

    @Test
    fun `rotated tokens that cannot be written are used and written later`() {
        for (failure in keystoreFailures) {
            val phone = signedInPhone()
            val s = phone.start()
            assertSessionOne(s)
            phone.writeFailure = failure
            assertTrue(s.saveTokensIfRefreshTokenIs("refresh-1", "access-2", "refresh-2", 900, "user-1"))
            assertEquals("access-2", s.getAccessToken())
            assertEquals("refresh-2", s.getRefreshToken())
            assertFalse(s.writeOwed())
            assertEquals("refresh-1", phone.start().getRefreshToken())
            phone.writeFailure = null
            assertTrue(s.writeOwed())
            assertEquals("refresh-2", phone.start().getRefreshToken())
        }
    }

    // -- A sign-out that does not reach the disk ------------------------------------------------------

    @Test
    fun `a removal that fails is owed and carried out at the next start`() {
        val phone = signedInPhone()
        val s = phone.start()
        val generation = s.getSessionGeneration()
        phone.file.failingCommits = 1

        assertFalse(s.clear())

        // Over in this process, and known to be still on the disk.
        assertNull(s.getAccessToken())
        assertNotEquals(generation, s.getSessionGeneration())
        assertEquals(OwedWrite.REMOVAL, s.owed.value)

        phone.file.restart()
        assertTrue("access_token" in phone.file.all)
        val next = phone.start()
        assertNull(next.getAccessToken())
        assertNull(next.getRefreshToken())
        assertFalse(next.isWriteOwed())
        assertEquals("https://a.example.com", next.getServerUrl())
        // For its end at the server, once.
        next.takeUnremoved()!!.let {
            assertEquals("refresh-1", it.refreshToken)
            assertEquals("https://a.example.com", it.serverUrl)
            assertFalse(it.toString().contains("refresh-1"))
        }
        assertNull(next.takeUnremoved())
        phone.file.restart()
        assertFalse("access_token" in phone.file.all)
    }

    @Test
    fun `an owed removal never meets a later session`() {
        val phone = signedInPhone()
        val s = phone.start()
        assertSessionOne(s)
        phone.file.failingCommits = 1
        assertFalse(s.clear())
        val note = phone.notes.all.toMap()
        assertTrue(s.saveSession(null, "access-2", "refresh-2", 900, "user-1"))
        assertFalse(s.isWriteOwed())
        // Even if the note itself had stayed behind.
        phone.notes.edit().apply { note.forEach { (k, v) -> putString(k, v as String) } }.commit()
        phone.file.restart()
        assertEquals("refresh-2", phone.start().getRefreshToken())
    }

    /** The first thing a new process does is a write: the note about the session still on the disk is honoured before it. */
    @Test
    fun `an owed removal is carried out before the first write`() {
        val phone = signedInPhone()
        phone.start().apply {
            phone.file.failingCommits = 1
            assertFalse(clear())
        }
        phone.file.restart()
        assertTrue(phone.start().saveServerUrl("https://b.example.com"))
        assertNull(phone.start().getRefreshToken())
    }

    /** Signed out by an earlier process that could not take the session off the disk. */
    private fun signedOutOnFullDisk() = signedInPhone().apply {
        val s = start()
        assertSessionOne(s)
        file.failingCommits = 1
        assertFalse(s.clear())
        file.restart()
        assertTrue("access_token" in file.all)
    }

    @Test
    fun `an owed removal waits while the stored session cannot be read`() {
        for (broken in listOf<Phone.(Exception?) -> Unit>({ formFailure = it }, { readFailure = it })) {
            val phone = signedOutOnFullDisk()
            val s = phone.start()
            phone.broken(java.security.ProviderException("busy"))

            // Not handed out, not deleted, not done, and nothing is stored beside it.
            assertNull(s.getRefreshToken())
            assertTrue(s.sessionUnreadable())
            assertFalse(s.clear())
            assertFalse(s.saveServerUrl("https://b.example.com"))
            assertNull(s.takeUnremoved())
            assertTrue("access_token" in phone.file.all)

            phone.broken(null)
            assertNull(s.getRefreshToken())
            assertFalse(s.sessionUnreadable())
            assertEquals("refresh-1", s.takeUnremoved()!!.refreshToken)
            phone.file.restart()
            assertFalse("access_token" in phone.file.all)
            assertEquals("https://a.example.com", phone.start().getServerUrl())
        }
    }

    @Test
    fun `a new address is never stored beside signed-out tokens`() {
        val prefs = ScriptedPreferences()
        val s = TokenStorage(prefs)
        s.saveSession("https://a.example.com", "access-1", "refresh-1", 900, "user-1")
        prefs.failures += java.io.IOException("key store")
        assertFalse(s.clear())
        assertTrue(prefs.contains("access_token"))

        assertTrue(s.saveServerUrl("https://b.example.com"))

        assertFalse(prefs.contains("access_token"))
        assertFalse(prefs.contains("refresh_token"))
        assertFalse(s.isWriteOwed())
        assertEquals("https://b.example.com", TokenStorage(prefs).getServerUrl())
    }

    @Test
    fun `a sign-out that cannot even be noted counts at once and is written later`() {
        val phone = signedInPhone()
        val s = phone.start()
        assertSessionOne(s)
        phone.file.failingCommits = 1
        phone.notes.failingCommits = 1

        assertFalse(s.clear())

        assertNull(s.getAccessToken())
        assertFalse(s.sessionUnreadable())
        assertEquals(OwedWrite.REMOVAL, s.owed.value)
        assertTrue(s.writeOwed())
        phone.file.restart()
        phone.notes.restart()
        assertFalse("access_token" in phone.file.all)
        assertNull(phone.start().getRefreshToken())
    }

    // -- One state for every reader -------------------------------------------------------------------

    @Test
    fun `no reader sees the tokens of one session with the server or generation of another`() {
        val s = TokenStorage(InMemorySharedPreferences())
        val stop = java.util.concurrent.atomic.AtomicBoolean()
        val wrong = java.util.concurrent.atomic.AtomicReference<String?>()
        val generations = java.util.concurrent.ConcurrentHashMap<Long, String>()
        val readers = List(3) {
            kotlin.concurrent.thread {
                while (!stop.get()) {
                    val now = s.sessionNow()
                    val name = now.accessToken?.removePrefix("access-") ?: "none"
                    if (now.accessToken != null && now.serverUrl != "https://$name.example.com") wrong.set("${now.serverUrl} with $name")
                    if (now.accessToken != null && now.refreshToken != "refresh-$name") wrong.set("mixed tokens")
                    // One generation names one session (or none).
                    val before = generations.putIfAbsent(now.generation, name)
                    if (before != null && before != name) wrong.set("generation ${now.generation}: $before and $name")
                }
            }
        }
        repeat(3_000) { i ->
            val name = if (i % 2 == 0) "a" else "b"
            s.saveSession("https://$name.example.com", "access-$name", "refresh-$name", 900, "u")
            if (i % 3 == 0) s.clear()
        }
        stop.set(true)
        readers.forEach { it.join() }
        assertNull(wrong.get())
    }

    /** Reading a store that fails never waits: the main thread reads here at every start. */
    @Test
    fun `a missing storage key deletes nothing, however often it is asked for`() {
        val phone = signedInPhone()
        val s = phone.start()
        phone.keystoreFails(StorageKeyMissingException())
        repeat(20) { assertNull(s.getAccessToken()) }
        assertTrue(s.sessionUnreadable())
        assertFalse(s.consumeStorageResetNotice())
        phone.keystoreFails(null)
        assertSessionOne(s)
    }
}
