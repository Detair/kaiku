package io.wolftown.kaiku.approval

import androidx.fragment.app.FragmentActivity
import io.mockk.mockk
import io.wolftown.kaiku.testutil.SigFixtures.DEVICE_ID
import io.wolftown.kaiku.testutil.SigFixtures.EXPIRES_AT
import io.wolftown.kaiku.testutil.SigFixtures.ORIGIN
import io.wolftown.kaiku.testutil.SigFixtures.USER_ID
import io.wolftown.kaiku.testutil.SigFixtures.V01_CONTEXT
import io.wolftown.kaiku.testutil.SigFixtures.b64u
import io.wolftown.kaiku.testutil.SigFixtures.bytes
import io.wolftown.kaiku.testutil.SigFixtures.challengeFor
import io.wolftown.kaiku.testutil.SigFixtures.unb64u
import io.wolftown.kaiku.testutil.SigFixtures.verifyP256
import kotlinx.coroutines.async
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
class DeviceSignerTest {

    private val keyStore = SoftwareApprovalKeyStore()
    private val activity: FragmentActivity = mockk(relaxed = true)
    private var pinned: String? = ORIGIN
    private val checks = ChallengeVerifier({ pinned }, { EXPIRES_AT - 30 })
    private val prompt = UvPrompt(title = 1, subtitle = "Sign in to Kaiku")

    @Test fun `signs exactly prefix decision lp response`() = runTest {
        keyStore.generate(ByteArray(32), UvPolicy.choose(30, true, true) as UvDecision.Use)
        val verifier = FakeUserVerifier(keyStore)
        val signer = DeviceSigner(keyStore, verifier, checks)
        val ch = challengeFor(SigKind.LOGIN, 1, V01_CONTEXT, "qr")

        val out = signer.sign(activity, ch, SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, bytes(0xa0..0xbf), prompt, keyStore.keyId())

        out as SignOutcome.Signed
        val expected = KaikuSig.message(unb64u(ch.signingPrefix), Decision.APPROVE, bytes(0xa0..0xbf))
        assertTrue(expected.contentEquals(verifier.signedMessages.single()))
        assertTrue(verifyP256(b64u(keyStore.publicKeySpki()!!), expected, out.signatureB64u))
        assertEquals(prompt, verifier.prompts.single())
        assertEquals(ch.challengeId, out.verified.challengeId)
    }

    @Test fun `rejected challenge never prompts`() = runTest {
        keyStore.generate(ByteArray(32), UvPolicy.choose(30, true, true) as UvDecision.Use)
        val verifier = FakeUserVerifier(keyStore)
        pinned = "https://other.example.com"
        val out = DeviceSigner(keyStore, verifier, checks)
            .sign(activity, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, ByteArray(0), prompt, keyStore.keyId())
        assertEquals(SignOutcome.Rejected(RejectReason.ORIGIN), out)
        assertTrue(verifier.prompts.isEmpty())
    }

    @Test fun `invalidated key maps to KeyInvalidated`() = runTest {
        keyStore.generate(ByteArray(32), UvPolicy.choose(30, true, true) as UvDecision.Use)
        keyStore.invalidated = true
        val out = DeviceSigner(keyStore, FakeUserVerifier(keyStore), checks)
            .sign(activity, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, ByteArray(0), prompt, keyStore.keyId())
        assertEquals(SignOutcome.Uv(UvResult.KeyInvalidated), out)
    }

    @Test fun `a key that cannot be found fails without a prompt and forgets nothing`() = runTest {
        val verifier = FakeUserVerifier(keyStore)
        var forgotten = 0
        val out = DeviceSigner(keyStore, verifier, checks, onKeyInvalidated = { forgotten++ })
            .sign(activity, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, ByteArray(0), prompt, "some-key")
        assertEquals(SignOutcome.Uv(UvResult.Failed("KEY_MISSING")), out)
        assertTrue(verifier.prompts.isEmpty())
        assertEquals(0, forgotten)
    }

    @Test fun `a removed screen lock invalidates the key, also when the key cannot be found`() = runTest {
        val verifier = FakeUserVerifier(keyStore).apply { deviceSecure = false }
        var forgotten = 0
        val out = DeviceSigner(keyStore, verifier, checks, onKeyInvalidated = { forgotten++ })
            .sign(activity, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, ByteArray(0), prompt, "some-key")
        assertEquals(SignOutcome.Uv(UvResult.KeyInvalidated), out)
        assertTrue(verifier.prompts.isEmpty())
        assertEquals(1, forgotten)
    }

    private suspend fun signWith(keyId: String?, verifier: UserVerifier, onInvalidated: () -> Unit = {}) =
        DeviceSigner(keyStore, verifier, checks, onKeyInvalidated = { onInvalidated() })
            .sign(activity, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, ByteArray(0), prompt, keyId)

    /** A key whose public key cannot be read is not "another key": the screen lock and the key itself decide. */
    @Test fun `a key that cannot be named still shows a removed screen lock or a missing key`() = runTest {
        val mine = newKey()
        for (prepare in listOf<() -> Unit>(
            { keyStore.publicKeyUnreadable = true },
            { keyStore.publicKeyFailure = java.security.ProviderException("busy") },
        )) {
            keyStore.publicKeyUnreadable = false
            keyStore.publicKeyFailure = null
            prepare()
            var forgotten = 0
            assertEquals(
                SignOutcome.Uv(UvResult.KeyInvalidated),
                signWith(mine, FakeUserVerifier(keyStore).apply { deviceSecure = false }) { forgotten++ },
            )
            assertEquals(1, forgotten)
        }
        keyStore.publicKeyFailure = null
        keyStore.publicKeyUnreadable = true
        assertEquals(SignOutcome.Uv(UvResult.Failed("KEY_MISSING")), signWith(mine, FakeUserVerifier(keyStore)))
    }

    /** The app's own verifier, without an answer from Android about the screen lock: nothing is given up. */
    @OptIn(ExperimentalCoroutinesApi::class)
    @Test fun `no answer about the screen lock is a failure that changes nothing`() = runTest {
        kotlinx.coroutines.Dispatchers.setMain(kotlinx.coroutines.test.UnconfinedTestDispatcher(testScheduler))
        try {
            val mine = newKey()
            keyStore.uvClass = UvClass.WINDOW_10S
            val secure: android.app.KeyguardManager = mockk { io.mockk.every { isDeviceSecure } returns true }
            // Missing at the first look, and at the second one, right before the screen-lock question.
            for (answers in listOf(listOf(null), listOf(secure, null))) {
                val host: FragmentActivity = mockk(relaxed = true) {
                    io.mockk.every { getSystemService(android.app.KeyguardManager::class.java) } returnsMany answers
                }
                var forgotten = 0
                val out = DeviceSigner(keyStore, BiometricUserVerifier(keyStore), checks, onKeyInvalidated = { forgotten++ })
                    .sign(host, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, ByteArray(0), prompt, mine)
                assertEquals(SignOutcome.Uv(UvResult.Failed("NO_KEYGUARD")), out)
                assertEquals(0, forgotten)
                assertTrue(keyStore.hasKey())
            }
        } finally {
            kotlinx.coroutines.Dispatchers.resetMain()
        }
    }

    @Test fun `cancel maps to Cancelled and returns no signature`() = runTest {
        keyStore.generate(ByteArray(32), UvPolicy.choose(30, true, true) as UvDecision.Use)
        val verifier = FakeUserVerifier(keyStore, result = UvResult.Cancelled)
        val out = DeviceSigner(keyStore, verifier, checks)
            .sign(activity, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.REPORT, ByteArray(0), prompt, keyStore.keyId())
        assertEquals(SignOutcome.Uv(UvResult.Cancelled), out)
    }

    @Test fun `an unexpected keystore failure is a failed result, not a crash`() = runTest {
        keyStore.generate(ByteArray(32), UvPolicy.choose(30, true, true) as UvDecision.Use)
        val throwing = object : UserVerifier {
            override suspend fun sign(activity: FragmentActivity, prompt: UvPrompt, message: ByteArray, keyId: String): UvResult =
                throw java.security.ProviderException("Keystore operation failed")
        }
        val out = DeviceSigner(keyStore, throwing, checks)
            .sign(activity, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, ByteArray(0), prompt, keyStore.keyId())
        assertTrue(out is SignOutcome.Uv && out.result is UvResult.Failed)
    }

    @Test fun `an invalidated key runs the invalidation hook once`() = runTest {
        keyStore.generate(ByteArray(32), UvPolicy.choose(30, true, true) as UvDecision.Use)
        keyStore.invalidated = true
        var hooked = 0
        val out = DeviceSigner(keyStore, FakeUserVerifier(keyStore), checks, onKeyInvalidated = { hooked++ })
            .sign(activity, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, ByteArray(0), prompt, keyStore.keyId())
        assertEquals(SignOutcome.Uv(UvResult.KeyInvalidated), out)
        assertEquals(1, hooked)
    }

    @Test fun `a failure that only reads like an invalidation never forgets the key`() = runTest {
        keyStore.generate(ByteArray(32), UvPolicy.choose(30, true, true) as UvDecision.Use)
        var reported = 0
        val throwing = object : UserVerifier {
            override suspend fun sign(activity: FragmentActivity, prompt: UvPrompt, message: ByteArray, keyId: String): UvResult =
                throw java.security.UnrecoverableKeyException("User changed or deleted their auth credentials")
        }
        val out = DeviceSigner(keyStore, throwing, checks) { reported++ }
            .sign(activity, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT, "qr"), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, bytes(0xa0..0xbf), prompt, keyStore.keyId())
        assertEquals(SignOutcome.Uv(UvResult.Failed("KEYSTORE_UnrecoverableKeyException")), out)
        assertEquals(0, reported)
        assertTrue(keyStore.hasKey())
    }

    @Test fun `the platform's permanent invalidation forgets the key`() = runTest {
        keyStore.generate(ByteArray(32), UvPolicy.choose(30, true, true) as UvDecision.Use)
        var reported = 0
        val invalidated: android.security.keystore.KeyPermanentlyInvalidatedException = io.mockk.mockk {
            io.mockk.every { cause } returns null
        }
        val throwing = object : UserVerifier {
            override suspend fun sign(activity: FragmentActivity, prompt: UvPrompt, message: ByteArray, keyId: String): UvResult =
                throw java.security.UnrecoverableKeyException("x").apply { initCause(invalidated) }
        }
        val out = DeviceSigner(keyStore, throwing, checks) { reported++ }
            .sign(activity, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT, "qr"), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, bytes(0xa0..0xbf), prompt, keyStore.keyId())
        assertEquals(SignOutcome.Uv(UvResult.KeyInvalidated), out)
        assertEquals(1, reported)
    }

    private fun newKey(): String {
        keyStore.delete()
        return keyStore.generate(ByteArray(32), UvPolicy.choose(30, true, true) as UvDecision.Use).keyId
    }

    @Test fun `another key in the alias is never signed with, prompted for or reported`() = runTest {
        val mine = newKey()
        val other = newKey()
        var reported = 0
        val verifier = FakeUserVerifier(keyStore)
        val out = DeviceSigner(keyStore, verifier, checks) { reported++ }
            .sign(activity, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, ByteArray(0), prompt, mine)
        assertEquals(SignOutcome.Uv(UvResult.Failed("KEY_CHANGED")), out)
        assertTrue(verifier.prompts.isEmpty())
        assertEquals(0, reported)
        assertEquals(other, keyStore.keyId())
    }

    @Test fun `a key replaced while the prompt is open is not signed with`() = runTest {
        val mine = newKey()
        val verifier = FakeUserVerifier(keyStore)
        verifier.gate = kotlinx.coroutines.CompletableDeferred()
        var reported = 0
        val signer = DeviceSigner(keyStore, verifier, checks) { reported++ }
        val job = async {
            signer.sign(activity, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, ByteArray(0), prompt, mine)
        }
        testScheduler.runCurrent()
        val other = newKey()
        verifier.gate!!.complete(Unit)
        assertEquals(SignOutcome.Uv(UvResult.Failed("KEY_CHANGED")), job.await())
        assertEquals(0, reported)
        assertEquals(other, keyStore.keyId())
    }

    @Test fun `a caller that holds no key signs nothing`() = runTest {
        newKey()
        val verifier = FakeUserVerifier(keyStore)
        val out = DeviceSigner(keyStore, verifier, checks)
            .sign(activity, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, ByteArray(0), prompt, null)
        assertEquals(SignOutcome.Uv(UvResult.Failed("KEY_CHANGED")), out)
        assertTrue(verifier.prompts.isEmpty())
    }

    @Test fun `the invalidation hook gets the key that was asked for`() = runTest {
        val mine = newKey()
        keyStore.invalidated = true
        val reported = mutableListOf<String?>()
        DeviceSigner(keyStore, FakeUserVerifier(keyStore), checks) { reported += it }
            .sign(activity, challengeFor(SigKind.LOGIN, 1, V01_CONTEXT), SigKind.LOGIN, USER_ID, DEVICE_ID, Decision.APPROVE, ByteArray(0), prompt, mine)
        assertEquals(listOf<String?>(mine), reported)
    }
}
