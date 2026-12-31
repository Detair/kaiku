package io.wolftown.kaiku.data.auth

import io.wolftown.kaiku.testutil.saveTokens
import io.wolftown.kaiku.testutil.saveClaimed
import io.wolftown.kaiku.testutil.markActive
import androidx.fragment.app.FragmentActivity
import io.mockk.coEvery
import io.mockk.coVerify
import io.mockk.mockk
import io.wolftown.kaiku.approval.DeviceStepUp
import io.wolftown.kaiku.approval.SoftwareApprovalKeyStore
import io.wolftown.kaiku.approval.StepUpOutcome
import io.wolftown.kaiku.approval.UvClass
import io.wolftown.kaiku.approval.UvDecision
import io.wolftown.kaiku.approval.UvPolicy
import io.wolftown.kaiku.data.api.AuthApi
import io.wolftown.kaiku.data.keydevice.KeyDeviceRepository
import io.wolftown.kaiku.data.keydevice.KeyDeviceState
import io.wolftown.kaiku.data.keydevice.LocalKeyDevice
import io.wolftown.kaiku.data.local.AuthState
import io.wolftown.kaiku.data.local.TokenStorage
import io.wolftown.kaiku.data.repository.AuthRepository
import io.wolftown.kaiku.domain.model.StepUpAction
import io.wolftown.kaiku.domain.model.StepUpGrant
import io.wolftown.kaiku.push.PushRegistrar
import io.wolftown.kaiku.testutil.FakeApprovalApi
import io.wolftown.kaiku.testutil.InMemoryKeyDeviceStore
import io.wolftown.kaiku.testutil.noTeardown
import io.wolftown.kaiku.testutil.InMemorySharedPreferences
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class KeyDeviceSignOutTest {

    private val activity: FragmentActivity = mockk(relaxed = true)

    private fun signOut(
        authRepository: AuthRepository,
        repo: KeyDeviceRepository,
        stepUp: DeviceStepUp,
        api: io.wolftown.kaiku.data.api.ApprovalApi,
        tokenStorage: TokenStorage = TokenStorage(InMemorySharedPreferences()).apply { saveServerUrl("https://chat.example.com") },
        removal: PhoneRemoval = mockk(),
    ) = KeyDeviceSignOut(authRepository, repo, stepUp, api, io.wolftown.kaiku.data.keydevice.KeyAnswers(repo), tokenStorage, removal)

    @Test fun `sign out keeps the key and sign out and remove deletes it`() = runTest {
        val keyStore = SoftwareApprovalKeyStore().apply {
            generate(ByteArray(32), UvPolicy.choose(30, true, true) as UvDecision.Use)
        }
        val authState = AuthState(backgroundScope)
        val tokenStorage = TokenStorage(InMemorySharedPreferences())
        tokenStorage.saveServerUrl("https://chat.example.com")
        val repo = KeyDeviceRepository(InMemoryKeyDeviceStore(), keyStore, authState, backgroundScope)
        val pushRegistrar: PushRegistrar = mockk(relaxed = true)
        val authApi: AuthApi = mockk(relaxed = true)
        val authRepository = AuthRepository(authApi, tokenStorage, authState, pushRegistrar, noTeardown(authState))
        authRepository.keyDevicePolicy = repo
        val stepUp: DeviceStepUp = mockk()
        val api = FakeApprovalApi()
        val signOut = signOut(authRepository, repo, stepUp, api, tokenStorage)

        fun signIn() {
            tokenStorage.saveTokens("a", "r", 900, "u1")
            authState.setLoggedIn("u1")
        }
        repo.saveClaimed(LocalKeyDevice("kd1", "u1", "https://chat.example.com", UvClass.PER_USE, "e1", null))
        signIn()
        repo.markActive("u1", "kd1")

        // "Sign out": the session ends, the key and the push subscription stay.
        signOut.signOut()
        assertEquals(KeyDeviceState.Lapsed("u1"), repo.current())
        assertTrue(keyStore.hasKey())
        coVerify(exactly = 0) { pushRegistrar.unregisterForLogout(any()) }

        // "Sign out and remove this phone": step-up for the own key device, DELETE, forget, push off.
        signIn()
        coEvery { stepUp.stepUp(activity, StepUpAction.KEY_DEVICE_REMOVE, "kd1", any()) } returns
            StepUpOutcome.Granted(StepUpGrant("key_device.remove", "kd1", "device", "t"))
        assertEquals(StepUpOutcome.Granted(StepUpGrant("key_device.remove", "kd1", "device", "t")), signOut.signOutAndRemovePhone(activity))
        assertTrue("removeKeyDevice:kd1" in api.calls)
        assertEquals(KeyDeviceState.None, repo.current())
        assertFalse(keyStore.hasKey())
        coVerify(exactly = 1) { pushRegistrar.unregisterForLogout(any()) }
        assertEquals(io.wolftown.kaiku.data.local.AuthSession.LoggedOut, authState.session.value)
    }

    @Test fun `remove this phone without a grant changes nothing`() = runTest {
        val keyStore = SoftwareApprovalKeyStore().apply {
            generate(ByteArray(32), UvPolicy.choose(30, true, true) as UvDecision.Use)
        }
        val authState = AuthState(backgroundScope)
        val repo = KeyDeviceRepository(InMemoryKeyDeviceStore(), keyStore, authState, backgroundScope)
        repo.saveClaimed(LocalKeyDevice("kd1", "u1", "https://chat.example.com", UvClass.PER_USE, "e1", null))
        authState.setLoggedIn("u1")
        repo.markActive("u1", "kd1")
        val stepUp: DeviceStepUp = mockk()
        coEvery { stepUp.stepUp(any(), any(), any(), any()) } returns StepUpOutcome.Cancelled
        val api = FakeApprovalApi()
        val signOut = signOut(mockk(relaxed = true), repo, stepUp, api)
        assertEquals(StepUpOutcome.Cancelled, signOut.signOutAndRemovePhone(activity))
        assertTrue(api.calls.isEmpty())
        assertEquals(KeyDeviceState.Active("u1"), repo.current())
    }

    private inner class Harness(scope: kotlinx.coroutines.CoroutineScope) {
        val keyStore = SoftwareApprovalKeyStore().apply { generate(ByteArray(32), UvPolicy.choose(30, true, true) as UvDecision.Use) }
        val authState = AuthState(scope)
        val tokenStorage = TokenStorage(InMemorySharedPreferences()).apply { saveServerUrl("https://chat.example.com") }
        val store = InMemoryKeyDeviceStore()
        val repo = KeyDeviceRepository(store, keyStore, authState, scope)
        val pushRegistrar: PushRegistrar = mockk(relaxed = true)
        val authRepository = AuthRepository(mockk<AuthApi>(relaxed = true), tokenStorage, authState, pushRegistrar, noTeardown(authState))
            .also { it.keyDevicePolicy = repo }
        val stepUp: DeviceStepUp = mockk()
        val api = FakeApprovalApi()
        val removal: PhoneRemoval = mockk()
        val signOut = signOut(authRepository, repo, stepUp, api, tokenStorage, removal)
        val grant = StepUpOutcome.Granted(StepUpGrant("key_device.remove", "kd1", "device", "t"))

        init {
            repo.saveClaimed(LocalKeyDevice("kd1", "u1", "https://chat.example.com", UvClass.PER_USE, "e1", null))
            tokenStorage.saveTokens("a", "r", 900, "u1")
            authState.setLoggedIn("u1")
            repo.markActive("u1", "kd1")
            coEvery { stepUp.stepUp(any(), StepUpAction.KEY_DEVICE_REMOVE, "kd1", any()) } returns grant
        }
    }

    /**
     * A key that is a key device only by the server's word about this install: the step-up the
     * server granted for this key's signature makes it one for good, so the removal the server
     * confirms is made on the phone too, and the phone signs out.
     */
    @Test fun `a provisional key is removed, forgotten and signed out`() = runTest {
        val h = Harness(backgroundScope)
        h.repo.update(h.repo.record.value!!) { it.copy(provisionalFrom = io.wolftown.kaiku.data.keydevice.KeyDevicePhase.CLAIMED) }

        assertEquals(h.grant, h.signOut.signOutAndRemovePhone(activity))

        assertTrue("removeKeyDevice:kd1" in h.api.calls)
        assertEquals(KeyDeviceState.None, h.repo.current())
        assertFalse(h.keyStore.hasKey())
        assertEquals(io.wolftown.kaiku.data.local.AuthSession.LoggedOut, h.authState.session.value)
    }

    /** The phone cannot note that the key is one for good: no removal request is sent, and the record and session stay. */
    @Test fun `a provisional key whose note cannot be written is not removed`() = runTest {
        val h = Harness(backgroundScope)
        h.repo.update(h.repo.record.value!!) { it.copy(provisionalFrom = io.wolftown.kaiku.data.keydevice.KeyDevicePhase.CLAIMED) }
        h.store.failWrites = true

        assertEquals(StepUpOutcome.Failed("NOT_SAVED"), h.signOut.signOutAndRemovePhone(activity))

        assertFalse(h.api.calls.any { it.startsWith("removeKeyDevice") })
        assertEquals(io.wolftown.kaiku.data.keydevice.KeyDevicePhase.CLAIMED, h.repo.record.value!!.provisionalFrom)
        assertTrue(h.keyStore.hasKey())
        assertTrue(h.authState.session.value is io.wolftown.kaiku.data.local.AuthSession.LoggedIn)
        assertEquals(io.wolftown.kaiku.R.string.confirm_removal_not_started, io.wolftown.kaiku.ui.auth.removalFailedText(StepUpOutcome.Failed("NOT_SAVED")))
    }

    /** The record was replaced while the step-up ran: noting the accepted key finds another record, and nothing is asked of the server. */
    @Test fun `a provisional key replaced during the removal is not removed`() = runTest {
        val h = Harness(backgroundScope)
        h.repo.update(h.repo.record.value!!) { it.copy(provisionalFrom = io.wolftown.kaiku.data.keydevice.KeyDevicePhase.CLAIMED) }
        coEvery { h.stepUp.stepUp(any(), StepUpAction.KEY_DEVICE_REMOVE, "kd1", any()) } answers {
            h.repo.saveClaimed(LocalKeyDevice(null, "u1", "https://chat.example.com", UvClass.PER_USE, "e2", "secret"))
            h.grant
        }

        assertEquals(StepUpOutcome.Failed("NOT_FORGOTTEN"), h.signOut.signOutAndRemovePhone(activity))

        assertFalse(h.api.calls.any { it.startsWith("removeKeyDevice") })
        assertEquals("e2", h.repo.local()!!.enrollmentId)
    }

    /**
     * The server removed this phone as a key (and ended the session with it), but the phone cannot
     * save that: it signs out the plain way, keeping the key record and its kept push registration,
     * and says the phone is no longer a key.
     */
    @Test fun `a removal the server confirmed signs out also when the phone cannot save it`() = runTest {
        val h = Harness(backgroundScope)
        h.store.failWrites = true

        assertEquals(StepUpOutcome.Failed("REMOVED_NOT_SAVED"), h.signOut.signOutAndRemovePhone(activity))

        assertTrue("removeKeyDevice:kd1" in h.api.calls)
        assertEquals(io.wolftown.kaiku.data.local.AuthSession.LoggedOut, h.authState.session.value)
        assertTrue(h.repo.local() != null)
        assertTrue(h.keyStore.hasKey())
        coVerify(exactly = 0) { h.pushRegistrar.unregisterForLogout(any()) }
        assertEquals(io.wolftown.kaiku.R.string.confirm_removal_not_saved, io.wolftown.kaiku.ui.auth.removalFailedText(StepUpOutcome.Failed("REMOVED_NOT_SAVED")))
    }

    /** The same for a key that was a key device only provisionally: its mark is cleared, then the forgetting cannot be saved. */
    @Test fun `a provisional key removed by the server signs out also when the phone cannot save it`() = runTest {
        val h = Harness(backgroundScope)
        h.repo.update(h.repo.record.value!!) { it.copy(provisionalFrom = io.wolftown.kaiku.data.keydevice.KeyDevicePhase.CLAIMED) }
        h.api.removed = { id ->
            h.store.failWrites = true
            io.wolftown.kaiku.domain.model.KeyDevice(id = id, label = "Pixel 8", state = io.wolftown.kaiku.domain.model.KeyDeviceStatus.REVOKED)
        }

        assertEquals(StepUpOutcome.Failed("REMOVED_NOT_SAVED"), h.signOut.signOutAndRemovePhone(activity))

        assertEquals(io.wolftown.kaiku.data.local.AuthSession.LoggedOut, h.authState.session.value)
        assertEquals(null, h.repo.record.value!!.provisionalFrom)
        assertTrue(h.keyStore.hasKey())
        coVerify(exactly = 0) { h.pushRegistrar.unregisterForLogout(any()) }
    }

    /** A record replaced before the forgetting is another one: nothing of it is forgotten, and the session stays. */
    @Test fun `a removal answered for a record replaced before the forgetting keeps the session`() = runTest {
        val h = Harness(backgroundScope)
        h.api.removed = { id ->
            h.repo.saveClaimed(LocalKeyDevice(null, "u1", "https://chat.example.com", UvClass.PER_USE, "e2", "secret"))
            io.wolftown.kaiku.domain.model.KeyDevice(id = id, label = "Pixel 8", state = io.wolftown.kaiku.domain.model.KeyDeviceStatus.REVOKED)
        }

        assertEquals(StepUpOutcome.Failed("NOT_FORGOTTEN"), h.signOut.signOutAndRemovePhone(activity))

        assertTrue(h.authState.session.value is io.wolftown.kaiku.data.local.AuthSession.LoggedIn)
        assertEquals("e2", h.repo.local()!!.enrollmentId)
    }

    @Test fun `a phone the server already removed is forgotten and signed out`() = runTest {
        val h = Harness(backgroundScope)
        // Revoked between the step-up and the DELETE (e.g. "Remove device now" by an admin).
        h.api.failWith = io.wolftown.kaiku.testutil.apiError(403, "KEY_DEVICE_REVOKED")

        assertEquals(h.grant, h.signOut.signOutAndRemovePhone(activity))

        assertEquals(KeyDeviceState.None, h.repo.current())
        assertFalse(h.keyStore.hasKey())
        assertEquals(io.wolftown.kaiku.data.local.AuthSession.LoggedOut, h.authState.session.value)
    }

    @Test fun `a removal code with another status than the server's own keeps the key and the session`() = runTest {
        val h = Harness(backgroundScope)
        h.api.failWith = io.wolftown.kaiku.testutil.apiError(500, "KEY_DEVICE_REVOKED")

        assertEquals(StepUpOutcome.Failed("KEY_DEVICE_REVOKED"), h.signOut.signOutAndRemovePhone(activity))

        assertEquals(KeyDeviceState.Active("u1"), h.repo.current())
        assertTrue(h.keyStore.hasKey())
    }

    @Test fun `a removal that did not go through keeps the key and the session`() = runTest {
        val h = Harness(backgroundScope)
        h.api.failWith = java.io.IOException("offline")

        assertEquals(StepUpOutcome.Failed("NETWORK"), h.signOut.signOutAndRemovePhone(activity))

        assertEquals(KeyDeviceState.Active("u1"), h.repo.current())
        assertTrue(h.keyStore.hasKey())
        coVerify(exactly = 0) { h.pushRegistrar.unregisterForLogout(any()) }
    }

    @Test fun `remove this phone finds its key-device id when the sign-in did not record it`() = runTest {
        val keyStore = SoftwareApprovalKeyStore().apply { generate(ByteArray(32), UvPolicy.choose(30, true, true) as UvDecision.Use) }
        val authState = AuthState(backgroundScope)
        val tokenStorage = TokenStorage(InMemorySharedPreferences()).apply { saveServerUrl("https://chat.example.com") }
        val repo = KeyDeviceRepository(InMemoryKeyDeviceStore(), keyStore, authState, backgroundScope)
        val authRepository = AuthRepository(mockk(relaxed = true), tokenStorage, authState, mockk(relaxed = true), noTeardown(authState))
        val stepUp: DeviceStepUp = mockk()
        val api = FakeApprovalApi().apply {
            devices = listOf(io.wolftown.kaiku.domain.model.KeyDevice("kd7", label = "Pixel 8", state = io.wolftown.kaiku.domain.model.KeyDeviceStatus.ACTIVE, isCurrent = true))
        }
        repo.saveClaimed(LocalKeyDevice(null, "u1", "https://chat.example.com", UvClass.PER_USE, "e1", null))
        tokenStorage.saveTokens("a", "r", 900, "u1")
        authState.setLoggedIn("u1")
        repo.markActive("u1", null)
        coEvery { stepUp.stepUp(activity, StepUpAction.KEY_DEVICE_REMOVE, "kd7", any()) } returns
            StepUpOutcome.Granted(StepUpGrant("key_device.remove", "kd7", "device", "t"))

        val out = signOut(authRepository, repo, stepUp, api, tokenStorage).signOutAndRemovePhone(activity)
        assertTrue(out is StepUpOutcome.Granted)
        assertTrue("removeKeyDevice:kd7" in api.calls)
    }

    @Test fun `a cancelled removal propagates the cancellation`() = runTest {
        val keyStore = SoftwareApprovalKeyStore().apply { generate(ByteArray(32), UvPolicy.choose(30, true, true) as UvDecision.Use) }
        val authState = AuthState(backgroundScope)
        val tokenStorage = TokenStorage(InMemorySharedPreferences()).apply { saveServerUrl("https://chat.example.com") }
        val repo = KeyDeviceRepository(InMemoryKeyDeviceStore(), keyStore, authState, backgroundScope)
        val authRepository = AuthRepository(mockk(relaxed = true), tokenStorage, authState, mockk(relaxed = true), noTeardown(authState))
        val stepUp: DeviceStepUp = mockk()
        val api: io.wolftown.kaiku.data.api.ApprovalApi = mockk(relaxed = true)
        repo.saveClaimed(LocalKeyDevice("kd1", "u1", "https://chat.example.com", UvClass.PER_USE, "e1", null))
        tokenStorage.saveTokens("a", "r", 900, "u1")
        authState.setLoggedIn("u1")
        repo.markActive("u1", "kd1")
        coEvery { stepUp.stepUp(activity, StepUpAction.KEY_DEVICE_REMOVE, "kd1", any()) } returns
            StepUpOutcome.Granted(StepUpGrant("key_device.remove", "kd1", "device", "t"))
        coEvery { api.removeKeyDevice("kd1") } throws kotlinx.coroutines.CancellationException("screen left")

        val thrown = runCatching { signOut(authRepository, repo, stepUp, api, tokenStorage).signOutAndRemovePhone(activity) }.exceptionOrNull()
        assertTrue(thrown is kotlin.coroutines.cancellation.CancellationException)
        // Nothing was forgotten for a removal that never finished.
        assertTrue(repo.local() != null)
    }

    @Test fun `the server's removal answer counts only when the session talks to the key's own server`() = runTest {
        val h = Harness(backgroundScope)
        // The configured server is not the key's (it cannot be while signed in with the key; the
        // answer is refused all the same).
        h.tokenStorage.saveServerUrl("https://other.example.com")
        h.api.failWith = io.wolftown.kaiku.testutil.apiError(403, "KEY_DEVICE_REVOKED")

        assertEquals(StepUpOutcome.Failed("KEY_DEVICE_REVOKED"), h.signOut.signOutAndRemovePhone(activity))

        assertTrue(h.keyStore.hasKey())
        assertTrue(h.repo.local() != null)
    }

    @Test fun `a removal answered for a record that is no longer the phone's forgets nothing`() = runTest {
        val h = Harness(backgroundScope)
        coEvery { h.stepUp.stepUp(any(), StepUpAction.KEY_DEVICE_REMOVE, "kd1", any()) } answers {
            // While the prompt is open the phone is set up again by another part of the app.
            h.repo.saveClaimed(LocalKeyDevice(null, "u1", "https://chat.example.com", UvClass.PER_USE, "e2", "secret"))
            h.grant
        }

        assertEquals(StepUpOutcome.Failed("NOT_FORGOTTEN"), h.signOut.signOutAndRemovePhone(activity))

        assertEquals("e2", h.repo.local()!!.enrollmentId)
        assertTrue(h.keyStore.hasKey())
    }

    /**
     * The removal of a signed-out phone is the removal operation's alone, its push clean-up
     * included: nothing here signs a session out of push (a session that is current by then is
     * not the removal's).
     */
    @Test fun `the removal of a signed-out phone never signs a session out of push`() = runTest {
        val h = Harness(backgroundScope)
        for (r in listOf(RemovalResult.Cancelled, RemovalResult.Removed, RemovalResult.Failed("NETWORK"))) {
            coEvery { h.removal.run(activity) } returns r
            assertEquals(r, h.signOut.removeSignedOutPhone(activity))
        }
        coVerify(exactly = 0) { h.pushRegistrar.unregisterForLogout(any()) }
        assertTrue(KeyDeviceSignOut::class.java.constructors.flatMap { it.parameterTypes.toList() }.none { it == PushRegistrar::class.java })
    }

    /** The contract's answer to a removal is the key device itself, now revoked; anything else decides nothing. */
    @Test fun `only the removal's own answer for this key device forgets it`() = runTest {
        for ((what, answer) in listOf<Pair<String, (String) -> io.wolftown.kaiku.domain.model.KeyDevice>>(
            "another key device" to { _ -> io.wolftown.kaiku.domain.model.KeyDevice(id = "kd9", label = "Pixel 8", state = io.wolftown.kaiku.domain.model.KeyDeviceStatus.REVOKED) },
            "still active" to { id -> io.wolftown.kaiku.domain.model.KeyDevice(id = id, label = "Pixel 8", state = io.wolftown.kaiku.domain.model.KeyDeviceStatus.ACTIVE) },
        )) {
            val h = Harness(backgroundScope)
            h.api.removed = answer
            assertEquals(what, StepUpOutcome.Failed("UNEXPECTED_ANSWER"), h.signOut.signOutAndRemovePhone(activity))
            assertEquals(what, KeyDeviceState.Active("u1"), h.repo.current())
            assertTrue(what, h.keyStore.hasKey())
        }
    }
}
