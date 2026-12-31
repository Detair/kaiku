package io.wolftown.kaiku.ui.shared

import androidx.fragment.app.FragmentActivity
import io.mockk.coEvery
import io.mockk.mockk
import io.wolftown.kaiku.R
import io.wolftown.kaiku.approval.StepUpOutcome
import io.wolftown.kaiku.data.auth.AccountStepUp
import io.wolftown.kaiku.data.auth.StepUpFailure
import io.wolftown.kaiku.data.keydevice.SetUpAgain
import io.wolftown.kaiku.domain.model.AccountRef
import io.wolftown.kaiku.domain.model.AccountRequestSummary
import io.wolftown.kaiku.testutil.FakeSecurityApi
import io.wolftown.kaiku.ui.admin.AdminUsersViewModel
import io.wolftown.kaiku.ui.auth.passkeyErrorRes
import io.wolftown.kaiku.ui.security.OpenRequestViewModel
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.UnconfinedTestDispatcher
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Before
import org.junit.Test

/** A key that is not found and a clock that is wrong are said as that, wherever this phone's key confirms something. */
@OptIn(ExperimentalCoroutinesApi::class)
class StepUpFailureTextTest {

    private val activity: FragmentActivity = mockk(relaxed = true)
    private val texts = mapOf("KEY_MISSING" to R.string.security_key_missing, "CHALLENGE_EXPIRED" to R.string.security_check_clock)

    @Before fun setUp() = Dispatchers.setMain(UnconfinedTestDispatcher())
    @After fun tearDown() = Dispatchers.resetMain()

    private fun failing(code: String): AccountStepUp = mockk { coEvery { stepUp(any(), any(), any()) } returns StepUpOutcome.Failed(code) }

    @Test fun `cancelling an open request says why the key did not confirm`() = runTest {
        for ((code, text) in texts) {
            val api = FakeSecurityApi()
            api.me = api.me.copy(openRequest = AccountRequestSummary(id = "rq1", state = "waiting", subject = AccountRef("u1", "anna")))
            val v = OpenRequestViewModel(api, failing(code))
            v.refresh("u1")
            v.cancel(activity)
            assertEquals(code, text, v.message.value)
        }
    }

    @Test fun `admin mode says why the key did not confirm`() = runTest {
        for ((code, text) in texts) {
            val v = AdminUsersViewModel(mockk(relaxed = true), failing(code), mockk())
            v.enter(activity)
            assertEquals(code, text, v.ui.value.message)
        }
    }

    @Test fun `adding a passkey says why the key did not confirm`() {
        for ((code, text) in texts) assertEquals(code, text, passkeyErrorRes(StepUpFailure(StepUpOutcome.Failed(code))))
        assertEquals(R.string.passkeys_error_failed, passkeyErrorRes(StepUpFailure(StepUpOutcome.Failed("NO_GRANT"))))
    }

    @Test fun `every end of setting the phone up again but success is said`() {
        for (r in SetUpAgain.entries) if (r == SetUpAgain.DONE) assertNull(setUpAgainText(r)) else checkNotNull(setUpAgainText(r))
    }
}
