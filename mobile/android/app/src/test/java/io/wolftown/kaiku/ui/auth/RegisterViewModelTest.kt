package io.wolftown.kaiku.ui.auth

import io.ktor.http.HttpStatusCode
import io.mockk.coEvery
import io.mockk.mockk
import io.wolftown.kaiku.R
import io.wolftown.kaiku.data.api.ApiException
import io.mockk.coVerify
import io.mockk.every
import io.wolftown.kaiku.data.api.EnrollmentApi
import io.wolftown.kaiku.data.api.ProbeResult
import io.wolftown.kaiku.data.api.ServerProbe
import io.wolftown.kaiku.data.local.TokenStorage
import io.wolftown.kaiku.data.repository.AuthRepository
import io.wolftown.kaiku.domain.model.EnrollmentIssued
import io.wolftown.kaiku.domain.model.RegistrationTicket
import io.wolftown.kaiku.ui.auth.setup.SetupEntry
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ExperimentalCoroutinesApi
import kotlinx.coroutines.test.StandardTestDispatcher
import kotlinx.coroutines.test.advanceUntilIdle
import kotlinx.coroutines.test.resetMain
import kotlinx.coroutines.test.runTest
import kotlinx.coroutines.test.setMain
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test

@OptIn(ExperimentalCoroutinesApi::class)
class RegisterViewModelTest {

    private lateinit var authRepository: AuthRepository
    private lateinit var enrollmentApi: EnrollmentApi
    private lateinit var viewModel: RegisterViewModel
    private val serverProbe: ServerProbe = mockk()

    @Before
    fun setUp() {
        Dispatchers.setMain(StandardTestDispatcher())
        authRepository = mockk(relaxed = true)
        enrollmentApi = mockk()
        coEvery { serverProbe.probe(any()) } returns ProbeResult.Ok(registrationOpen = true)
        val tokenStorage: TokenStorage = mockk { every { getServerUrl() } returns "https://chat.example.com" }
        viewModel = RegisterViewModel(authRepository, enrollmentApi, tokenStorage, Registrations(), serverProbe)
    }

    @After
    fun tearDown() {
        Dispatchers.resetMain()
    }

    @Test
    fun `taken username exposes a string resource, not the server message`() = runTest {
        coEvery { authRepository.register("anna", "pw", null, null, "https://chat.example.com") } returns
            Result.failure(ApiException(HttpStatusCode.Conflict, "Username already exists", "USER_EXISTS"))

        viewModel.onUsernameChanged("anna")
        viewModel.onPasswordChanged("pw")
        viewModel.onRegisterClicked()
        advanceUntilIdle()

        val state = viewModel.uiState.value
        assertEquals(R.string.auth_register_username_taken, state.errorRes)
        assertTrue(!state.isLoading)
    }

    @Test
    fun `unknown failure shows the generic registration copy and clearError resets it`() = runTest {
        coEvery { authRepository.register("anna", "pw", null, null, "https://chat.example.com") } returns
            Result.failure(IllegalStateException("raw"))

        viewModel.onUsernameChanged("anna")
        viewModel.onPasswordChanged("pw")
        viewModel.onRegisterClicked()
        advanceUntilIdle()

        assertEquals(R.string.auth_register_failed, viewModel.uiState.value.errorRes)
        viewModel.clearError()
        assertNull(viewModel.uiState.value.errorRes)
    }

    @Test
    fun `register binds this phone with the ticket and no code`() = runTest {
        coEvery { authRepository.register("anna", "pw", null, null, "https://chat.example.com") } returns
            Result.success(RegistrationTicket("u", "anna", "2026-11-03T12:30:00Z", "ticket-secret"))
        coEvery { enrollmentApi.issueWithTicket("ticket-secret", "https://chat.example.com") } returns
            EnrollmentIssued("e1", "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8", "https://chat.example.com/setup#v=1&t=x", "t")

        viewModel.onUsernameChanged("anna")
        viewModel.onPasswordChanged("pw")
        viewModel.onRegisterClicked()
        advanceUntilIdle()

        coVerify { enrollmentApi.issueWithTicket("ticket-secret", "https://chat.example.com") }
        assertEquals(
            SetupEntry("https://chat.example.com", "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8", SetupEntry.Source.TICKET, ticket = "ticket-secret"),
            viewModel.uiState.value.setupEntry,
        )
        assertNull(viewModel.uiState.value.errorRes)
    }

    @Test
    fun `a failed issuance after the account was created retries with the same ticket`() = runTest {
        coEvery { authRepository.register("anna", "pw", null, null, "https://chat.example.com") } returns
            Result.success(io.wolftown.kaiku.domain.model.RegistrationTicket("u1", "anna", "2026-11-03T12:30:00Z", "ticket-1"))
        coEvery { enrollmentApi.issueWithTicket("ticket-1", "https://chat.example.com") } throws java.io.IOException("offline") andThen
            io.wolftown.kaiku.domain.model.EnrollmentIssued("e1", "setup-token", "https://chat.example.com/setup#v=1&t=x", "2026-11-03T12:10:00Z")
        viewModel.onUsernameChanged("anna")
        viewModel.onPasswordChanged("pw")
        viewModel.onRegisterClicked()
        advanceUntilIdle()
        assertTrue(viewModel.uiState.value.errorRes != null)

        viewModel.onRegisterClicked() // "Create account" again
        advanceUntilIdle()
        io.mockk.coVerify(exactly = 1) { authRepository.register(any(), any(), any(), any(), any(), any()) }
        assertEquals("ticket-1", viewModel.uiState.value.setupEntry?.ticket)
        viewModel.onSetupStarted()
        assertNull(viewModel.uiState.value.setupEntry)
    }

    @Test
    fun `the password and the setup code leave the form with the request`() = runTest {
        coEvery { serverProbe.probe(any()) } returns ProbeResult.Ok(registrationOpen = false, setupCodeRequired = true)
        coEvery { authRepository.register(any(), any(), any(), any(), any(), any()) } coAnswers { kotlinx.coroutines.awaitCancellation() }
        val vm = newViewModel()
        advanceUntilIdle()
        vm.onUsernameChanged("anna")
        vm.onPasswordChanged("pw")
        vm.onSetupCodeChanged("abcd-efgh")
        vm.onRegisterClicked()
        advanceUntilIdle()
        coVerify { authRepository.register("anna", "pw", null, null, "https://chat.example.com", "abcd-efgh") }
        assertEquals("", vm.uiState.value.password)
        assertEquals("", vm.uiState.value.setupCode)
        assertEquals("anna", vm.uiState.value.username)
    }

    @Test
    fun `a double tap registers once`() = runTest {
        coEvery { authRepository.register(any(), any(), any(), any(), any(), any()) } returns Result.failure(java.io.IOException("x"))
        viewModel.onUsernameChanged("anna")
        viewModel.onPasswordChanged("pw")
        viewModel.onRegisterClicked()
        viewModel.onRegisterClicked()
        advanceUntilIdle()
        io.mockk.coVerify(exactly = 1) { authRepository.register(any(), any(), any(), any(), any(), any()) }
    }

    @Test
    fun `an expired ticket is dropped so the next try registers again`() = runTest {
        coEvery { authRepository.register("anna", "pw", null, null, "https://chat.example.com") } returns
            Result.success(io.wolftown.kaiku.domain.model.RegistrationTicket("u1", "anna", "2026-11-03T12:30:00Z", "ticket-1"))
        coEvery { enrollmentApi.issueWithTicket("ticket-1", "https://chat.example.com") } throws
            ApiException(HttpStatusCode.NotFound, "x", "REGISTRATION_TICKET_INVALID")
        viewModel.onUsernameChanged("anna")
        viewModel.onPasswordChanged("pw")
        viewModel.onRegisterClicked()
        advanceUntilIdle()
        assertEquals(io.wolftown.kaiku.R.string.auth_register_ticket_expired, viewModel.uiState.value.errorRes)
        viewModel.onPasswordChanged("pw") // typed again: it left the form with the first request
        viewModel.onRegisterClicked()
        advanceUntilIdle()
        io.mockk.coVerify(exactly = 2) { authRepository.register(any(), any(), any(), any(), any(), any()) }
    }

    /**
     * A ticket is kept only for the server it was issued by: after the address changed, "Create
     * account" registers anew on the new server and the old ticket is never sent there.
     */
    @Test
    fun `a kept ticket is not used for another server`() = runTest {
        var configured = "https://chat.example.com"
        val tokens: TokenStorage = mockk { every { getServerUrl() } answers { configured } }
        val vm = RegisterViewModel(authRepository, enrollmentApi, tokens, Registrations(), serverProbe)
        coEvery { authRepository.register("anna", "pw", null, null, any()) } returnsMany listOf(
            Result.success(RegistrationTicket("u1", "anna", "2026-11-03T12:30:00Z", "ticket-a")),
            Result.success(RegistrationTicket("u2", "anna", "2026-11-03T12:30:00Z", "ticket-b")),
        )
        coEvery { enrollmentApi.issueWithTicket(any(), any()) } throws java.io.IOException("offline")
        vm.onUsernameChanged("anna")
        vm.onPasswordChanged("pw")
        vm.onRegisterClicked()
        advanceUntilIdle()
        configured = "https://other.example.org"
        vm.onPasswordChanged("pw")
        vm.onRegisterClicked()
        advanceUntilIdle()
        coVerify(exactly = 1) { authRepository.register("anna", "pw", null, null, "https://other.example.org") }
        coVerify(exactly = 0) { enrollmentApi.issueWithTicket("ticket-a", "https://other.example.org") }
        coVerify { enrollmentApi.issueWithTicket("ticket-b", "https://other.example.org") }
    }

    private fun newViewModel() = RegisterViewModel(
        authRepository, enrollmentApi, mockk { every { getServerUrl() } returns "https://chat.example.com" }, Registrations(), serverProbe,
    )

    private val codeRefused = ApiException(HttpStatusCode.Forbidden, "server text", "SETUP_CODE_REQUIRED")

    @Test
    fun `a server without accounts shows the setup code field and gets the code`() = runTest {
        coEvery { serverProbe.probe(any()) } returns ProbeResult.Ok(registrationOpen = false, setupCodeRequired = true)
        coEvery { authRepository.register(any(), any(), any(), any(), any(), any()) } returns Result.failure(codeRefused)
        val vm = newViewModel()
        advanceUntilIdle()
        assertTrue(vm.uiState.value.setupCodeNeeded)

        vm.onUsernameChanged("anna")
        vm.onPasswordChanged("pw")
        vm.onSetupCodeChanged(" abcd-efgh ")
        vm.onRegisterClicked()
        advanceUntilIdle()

        coVerify { authRepository.register("anna", "pw", null, null, "https://chat.example.com", "abcd-efgh") }
        assertEquals(R.string.auth_register_setup_code_wrong, vm.uiState.value.errorRes)
        assertTrue("abcd-efgh" !in vm.uiState.value.toString())
    }

    @Test
    fun `a refusal for a missing setup code brings up the field`() = runTest {
        coEvery { authRepository.register(any(), any(), any(), any(), any(), any()) } returns Result.failure(codeRefused)
        val vm = newViewModel()
        advanceUntilIdle()
        assertTrue(!vm.uiState.value.setupCodeNeeded)

        vm.onUsernameChanged("anna")
        vm.onPasswordChanged("pw")
        vm.onRegisterClicked()
        advanceUntilIdle()

        assertTrue(vm.uiState.value.setupCodeNeeded)
        assertEquals(R.string.auth_register_setup_code_needed, vm.uiState.value.errorRes)
    }
}
