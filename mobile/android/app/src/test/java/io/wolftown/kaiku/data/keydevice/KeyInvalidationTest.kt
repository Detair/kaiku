package io.wolftown.kaiku.data.keydevice

import io.mockk.every
import io.mockk.mockk
import io.wolftown.kaiku.approval.SoftwareApprovalKeyStore
import io.wolftown.kaiku.approval.UvClass
import io.wolftown.kaiku.approval.UvDecision
import io.wolftown.kaiku.approval.UvPolicy
import io.wolftown.kaiku.approval.keyId
import io.wolftown.kaiku.data.local.AuthState
import io.wolftown.kaiku.data.repository.AuthRepository
import io.wolftown.kaiku.testutil.FakeApprovalApi
import io.wolftown.kaiku.testutil.InMemoryKeyDeviceStore
import io.wolftown.kaiku.testutil.markActive
import io.wolftown.kaiku.testutil.saveClaimed
import kotlinx.coroutines.launch
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class KeyInvalidationTest {

    private val use = UvPolicy.choose(30, true, true) as UvDecision.Use
    private val keyStore = SoftwareApprovalKeyStore().apply { generate(ByteArray(32), use) }

    private fun local() = LocalKeyDevice("kd1", "u1", "https://chat.example.com", UvClass.PER_USE, "e1", null)

    @Test fun `an invalidated key is forgotten even when its screen is left during the report`() = runTest {
        val authState = AuthState(backgroundScope).apply { setLoggedIn("u1") }
        val repo = KeyDeviceRepository(InMemoryKeyDeviceStore(), keyStore, authState, backgroundScope)
        repo.saveClaimed(local())
        repo.markActive("u1", "kd1")
        val api = FakeApprovalApi().apply { reportHangs = true }
        val auth: AuthRepository = mockk { every { hasLiveSession() } returns true }
        val key = keyStore.keyId()
        val job = launch { KeyInvalidation(api, repo, auth).handle(key) }
        testScheduler.runCurrent()
        job.cancel() // the screen that found out is left
        testScheduler.advanceUntilIdle()
        assertNull(repo.local())
        assertEquals(listOf("reportInvalidated:kd1"), api.calls)
    }

    @Test fun `a signature that failed on an older key never forgets the key the phone has now`() = runTest {
        val authState = AuthState(backgroundScope)
        val repo = KeyDeviceRepository(InMemoryKeyDeviceStore(), keyStore, authState, backgroundScope)
        val old = keyStore.keyId()
        // Meanwhile that key was replaced by a new setup, which stored its claim.
        keyStore.delete()
        val now = keyStore.generate(ByteArray(32), use).keyId
        repo.saveClaimed(local())
        val api = FakeApprovalApi()
        val auth: AuthRepository = mockk { every { hasLiveSession() } returns true }

        KeyInvalidation(api, repo, auth).handle(old)

        assertNotNull(repo.local())
        assertEquals(now, keyStore.keyId())
        assertTrue(api.calls.isEmpty())
    }

    @Test fun `a record whose key is missing is forgotten`() = runTest {
        val authState = AuthState(backgroundScope)
        keyStore.delete()
        val repo = KeyDeviceRepository(InMemoryKeyDeviceStore(), keyStore, authState, backgroundScope)
        repo.saveClaimed(local())
        KeyInvalidation(FakeApprovalApi(), repo, mockk { every { hasLiveSession() } returns false }).handle(null)
        assertNull(repo.local())
    }

    // -- "Set this phone up again" ------------------------------------------------------------------

    private fun kotlinx.coroutines.test.TestScope.signedInKeyPhone(store: InMemoryKeyDeviceStore = InMemoryKeyDeviceStore()): KeyDeviceRepository {
        val authState = AuthState(backgroundScope).apply { setLoggedIn("u1") }
        return KeyDeviceRepository(store, keyStore, authState, backgroundScope).apply {
            saveClaimed(this@KeyInvalidationTest.local())
            markActive("u1", "kd1")
        }
    }

    private fun auth(live: Boolean = true): AuthRepository = mockk(relaxed = true) { every { hasLiveSession() } returns live }

    @Test fun `a key that stays missing is given up on the person's word`() = runTest {
        val repo = signedInKeyPhone()
        val api = FakeApprovalApi()
        val auth = auth()
        val invalidation = KeyInvalidation(api, repo, auth)
        assertTrue(invalidation.canSetUpAgain())
        keyStore.delete()

        assertEquals(SetUpAgain.DONE, invalidation.setUpAgain())

        assertEquals(listOf("reportInvalidated:kd1"), api.calls)
        assertNull(repo.local())
        io.mockk.coVerify(exactly = 1) { auth.logout() }
    }

    @Test fun `a key that is there again is not given up`() = runTest {
        val repo = signedInKeyPhone()
        val api = FakeApprovalApi()
        assertEquals(SetUpAgain.KEY_FOUND, KeyInvalidation(api, repo, auth()).setUpAgain())
        // Nor while the Keystore cannot say.
        keyStore.publicKeyFailure = java.security.ProviderException("busy")
        assertEquals(SetUpAgain.NOT_POSSIBLE, KeyInvalidation(api, repo, auth()).setUpAgain())
        keyStore.publicKeyFailure = null
        assertTrue(api.calls.isEmpty())
        assertNotNull(repo.local())
        assertTrue(keyStore.hasKey())
    }

    @Test fun `without the server's word the phone keeps its record`() = runTest {
        val repo = signedInKeyPhone()
        keyStore.delete()
        val auth = auth()
        val hanging = FakeApprovalApi().apply { reportHangs = true }
        assertEquals(SetUpAgain.NOT_REMOVED, KeyInvalidation(hanging, repo, auth).setUpAgain())
        val offline: io.wolftown.kaiku.data.api.ApprovalApi = mockk { io.mockk.coEvery { reportInvalidated(any()) } throws java.io.IOException("offline") }
        assertEquals(SetUpAgain.NOT_REMOVED, KeyInvalidation(offline, repo, auth).setUpAgain())
        assertNotNull(repo.local())
        io.mockk.coVerify(exactly = 0) { auth.logout() }
    }

    @Test fun `a signed-out phone cannot be removed without its key`() = runTest {
        val repo = signedInKeyPhone()
        keyStore.delete()
        val api = FakeApprovalApi()
        val invalidation = KeyInvalidation(api, repo, auth(live = false))
        assertEquals(false, invalidation.canSetUpAgain())
        assertEquals(SetUpAgain.NOT_POSSIBLE, invalidation.setUpAgain())
        assertTrue(api.calls.isEmpty())
        assertNotNull(repo.local())
    }

    @Test fun `a phone removed at the server signs out and later only deletes its record`() = runTest {
        val store = InMemoryKeyDeviceStore()
        val repo = signedInKeyPhone(store)
        keyStore.delete()
        store.failWrites = true
        val api = FakeApprovalApi()
        val auth = auth()
        val dropped = mutableListOf<String>()
        val invalidation = KeyInvalidation(api, repo, auth) { dropped += it }

        assertEquals(SetUpAgain.NOT_FORGOTTEN, invalidation.setUpAgain())
        io.mockk.coVerify(exactly = 1) { auth.logout() }
        assertNotNull(repo.local())

        // Signed out now: the way on is still offered, and the server is not asked again.
        every { auth.hasLiveSession() } returns false
        assertTrue(invalidation.deletionOwed())
        assertTrue(invalidation.canSetUpAgain())
        assertEquals(SetUpAgain.NOT_FORGOTTEN, invalidation.setUpAgain())
        store.failWrites = false
        assertEquals(SetUpAgain.DONE, invalidation.setUpAgain())

        assertNull(repo.local())
        assertEquals(false, invalidation.deletionOwed())
        assertEquals(listOf("reportInvalidated:kd1"), api.calls)
        assertEquals(listOf("u1"), dropped)
        io.mockk.coVerify(exactly = 1) { auth.logout() }
    }
}
