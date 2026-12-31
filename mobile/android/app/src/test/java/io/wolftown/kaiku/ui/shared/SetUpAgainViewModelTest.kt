package io.wolftown.kaiku.ui.shared

import io.mockk.coEvery
import io.mockk.coVerify
import io.mockk.every
import io.mockk.mockk
import io.wolftown.kaiku.R
import io.wolftown.kaiku.data.keydevice.KeyInvalidation
import io.wolftown.kaiku.data.keydevice.SetUpAgain
import io.wolftown.kaiku.navigation.PhoneSetupRequest
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.runCurrent
import kotlinx.coroutines.test.runTest
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
class SetUpAgainViewModelTest {

    private val invalidation: KeyInvalidation = mockk { every { canSetUpAgain() } returns true }

    @After fun tearDown() = PhoneSetupRequest.done()

    @Test fun `nothing happens before the person confirmed`() = runTest {
        val v = SetUpAgainViewModel(invalidation, backgroundScope)
        assertTrue(v.offered)
        runCurrent()
        assertFalse(v.ui.value.working)
        coVerify(exactly = 0) { invalidation.setUpAgain() }
        assertFalse(PhoneSetupRequest.pending.value)
    }

    @Test fun `a double tap removes the phone once`() = runTest {
        val gate = CompletableDeferred<Unit>()
        coEvery { invalidation.setUpAgain() } coAnswers { gate.await(); SetUpAgain.DONE }
        val v = SetUpAgainViewModel(invalidation, backgroundScope)
        v.confirmed()
        v.confirmed()
        runCurrent()
        v.confirmed()
        assertTrue(v.ui.value.working)
        assertFalse(PhoneSetupRequest.pending.value)
        gate.complete(Unit)
        runCurrent()
        coVerify(exactly = 1) { invalidation.setUpAgain() }
        assertEquals(SetUpAgainUi(), v.ui.value)
        assertTrue(PhoneSetupRequest.pending.value)
    }

    @Test fun `a deletion that failed here is said and can be tried again`() = runTest {
        coEvery { invalidation.setUpAgain() } returnsMany listOf(SetUpAgain.NOT_FORGOTTEN, SetUpAgain.DONE)
        val v = SetUpAgainViewModel(invalidation, backgroundScope)
        v.confirmed()
        runCurrent()
        assertEquals(R.string.security_set_up_again_not_deleted, v.ui.value.error)
        assertFalse(PhoneSetupRequest.pending.value)
        v.confirmed()
        runCurrent()
        assertNull(v.ui.value.error)
        assertTrue(PhoneSetupRequest.pending.value)
    }
}
