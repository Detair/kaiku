package io.wolftown.kaiku.ui.auth

import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.autofill.ContentType
import androidx.compose.ui.platform.LocalAutofillManager
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.contentType
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.annotation.StringRes
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dagger.hilt.android.lifecycle.HiltViewModel
import io.wolftown.kaiku.R
import io.wolftown.kaiku.data.api.ApiException
import io.wolftown.kaiku.data.api.EnrollmentApi
import io.wolftown.kaiku.data.api.ProbeResult
import io.wolftown.kaiku.data.api.ServerProbe
import io.wolftown.kaiku.data.local.TokenStorage
import io.wolftown.kaiku.data.repository.AuthRepository
import io.wolftown.kaiku.domain.KaikuPayloads
import io.wolftown.kaiku.ui.auth.setup.SetupEntry
import kotlin.coroutines.cancellation.CancellationException
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import javax.inject.Inject

data class RegisterUiState(
    val username: String = "",
    val email: String = "",
    val password: String = "",
    val displayName: String = "",
    /** The server's own setup code, asked for only while [setupCodeNeeded]. */
    val setupCode: String = "",
    /** The server has no account yet: the first one needs its setup code. */
    val setupCodeNeeded: Boolean = false,
    val isLoading: Boolean = false,
    /** `@StringRes` of the current error, or null. Server message text is never shown. */
    @StringRes val errorRes: Int? = null,
    /** F8: the account exists; this phone's own setup (bound by the ticket) comes next. */
    val setupEntry: SetupEntry? = null,
) {
    // Never print the password or the setup code (logs, crash reports).
    override fun toString(): String =
        "RegisterUiState(username=$username, setupCodeNeeded=$setupCodeNeeded, isLoading=$isLoading, errorRes=$errorRes)"
}

@HiltViewModel
class RegisterViewModel @Inject constructor(
    private val authRepository: AuthRepository,
    private val enrollmentApi: EnrollmentApi,
    private val tokenStorage: TokenStorage,
    private val registrations: Registrations,
    private val serverProbe: ServerProbe,
) : ViewModel() {

    private val _uiState = MutableStateFlow(RegisterUiState())
    val uiState: StateFlow<RegisterUiState> = _uiState.asStateFlow()

    init {
        // A server without any account asks for its setup code. If this check fails, the refusal
        // of the registration still brings up the field.
        tokenStorage.getServerUrl()?.let { server ->
            viewModelScope.launch {
                val found = serverProbe.probe(server)
                if (found is ProbeResult.Ok && found.setupCodeRequired) _uiState.update { it.copy(setupCodeNeeded = true) }
            }
        }
    }

    fun onSetupCodeChanged(code: String) {
        _uiState.update { it.copy(setupCode = code) }
    }

    fun onUsernameChanged(username: String) {
        _uiState.update { it.copy(username = username) }
    }

    fun onEmailChanged(email: String) {
        _uiState.update { it.copy(email = email) }
    }

    fun onPasswordChanged(password: String) {
        _uiState.update { it.copy(password = password) }
    }

    fun onDisplayNameChanged(displayName: String) {
        _uiState.update { it.copy(displayName = displayName) }
    }

    /**
     * The ticket of an account this screen already created (30 min, C27), with the name and the
     * server it was created on: a retry after a failed issuance only issues again, it never
     * registers the same name twice, and the ticket only ever goes to its server.
     */
    private class Created(val username: String, val origin: String, val ticket: String)

    private var created: Created? = null

    fun onRegisterClicked() {
        val state = _uiState.value
        if (state.isLoading) return
        _uiState.update { it.copy(isLoading = true, errorRes = null) }

        // The server is fixed now, before anything is sent: every request of this registration
        // goes to it, and its ticket never goes anywhere else.
        val origin = tokenStorage.getServerUrl()?.let(KaikuPayloads::canonicalOrigin)
        if (origin == null) {
            _uiState.update { it.copy(isLoading = false, errorRes = R.string.auth_register_failed) }
            return
        }
        // The secrets leave the form with the request; [state] carries them only until it is answered.
        _uiState.update { it.copy(password = "", setupCode = "") }
        viewModelScope.launch {
            registrations.during { register(state, origin) }
        }
    }

    private suspend fun register(state: RegisterUiState, origin: String) {
        val email = state.email.ifBlank { null }
        val displayName = state.displayName.ifBlank { null }
        // A ticket of another server (the address changed since) is not used, and not sent.
        val kept = created?.takeIf { it.username == state.username && it.origin == origin }?.ticket
        val setupCode = state.setupCode.trim().ifEmpty { null }?.takeIf { state.setupCodeNeeded }
        val ticket = kept ?: authRepository.register(
            state.username,
            state.password,
            email,
            displayName,
            origin,
            setupCode,
        ).getOrElse { exception ->
            val codeRefused = exception is ApiException && exception.normalizedCode == "SETUP_CODE_REQUIRED"
            _uiState.update {
                it.copy(
                    isLoading = false,
                    setupCodeNeeded = it.setupCodeNeeded || codeRefused,
                    // The server gives one answer for "no code" and "wrong code"; the phone knows which it sent.
                    errorRes = if (codeRefused && setupCode != null) R.string.auth_register_setup_code_wrong else AuthErrorMapper.register(exception),
                )
            }
            return
        }.ticket
        created = Created(state.username, origin, ticket)
        // F8: no session; the ticket binds this phone's own key (claim without a code).
        try {
            val issued = enrollmentApi.issueWithTicket(ticket, origin)
            val entry = SetupEntry(origin, issued.setupToken, SetupEntry.Source.TICKET, ticket = ticket)
            _uiState.update { it.copy(isLoading = false, setupEntry = entry) }
        } catch (e: CancellationException) {
            throw e
        } catch (e: Exception) {
            // An expired ticket (30 min) is gone with its unconfirmed account: register again.
            if (e is ApiException && e.normalizedCode == "REGISTRATION_TICKET_INVALID") created = null
            _uiState.update { it.copy(isLoading = false, errorRes = AuthErrorMapper.register(e)) }
        }
    }

    fun clearError() {
        _uiState.update { it.copy(errorRes = null) }
    }

    /** Called once the setup took the entry: coming back here never replays it. */
    fun onSetupStarted() {
        _uiState.update { it.copy(setupEntry = null) }
    }
}

@Composable
fun RegisterScreen(
    onNavigateToLogin: () -> Unit,
    onRegistered: (SetupEntry) -> Unit,
    viewModel: RegisterViewModel = androidx.hilt.navigation.compose.hiltViewModel()
) {
    val uiState by viewModel.uiState.collectAsState()

    val autofill = LocalAutofillManager.current

    LaunchedEffect(uiState.setupEntry) {
        uiState.setupEntry?.let {
            viewModel.onSetupStarted()
            onRegistered(it)
        }
    }

    Column(
        modifier = Modifier
            .fillMaxSize()
            .windowInsetsPadding(WindowInsets.safeDrawing)
            .verticalScroll(rememberScrollState())
            .padding(horizontal = 24.dp, vertical = 48.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.Center
    ) {
        Text(
            text = stringResource(R.string.auth_register_heading),
            style = MaterialTheme.typography.headlineMedium,
            color = MaterialTheme.colorScheme.primary
        )

        Spacer(modifier = Modifier.height(8.dp))

        Text(
            text = stringResource(R.string.auth_register_subtitle),
            style = MaterialTheme.typography.bodyLarge,
            color = MaterialTheme.colorScheme.onSurfaceVariant
        )

        Spacer(modifier = Modifier.height(32.dp))

        if (uiState.setupCodeNeeded) {
            OutlinedTextField(
                value = uiState.setupCode,
                onValueChange = viewModel::onSetupCodeChanged,
                label = { Text(stringResource(R.string.auth_register_setup_code)) },
                supportingText = { Text(stringResource(R.string.auth_register_setup_code_hint)) },
                singleLine = true,
                keyboardOptions = KeyboardOptions(
                    keyboardType = KeyboardType.Password,
                    imeAction = ImeAction.Next
                ),
                modifier = Modifier.fillMaxWidth(),
                enabled = !uiState.isLoading
            )

            Spacer(modifier = Modifier.height(12.dp))
        }

        OutlinedTextField(
            value = uiState.username,
            onValueChange = viewModel::onUsernameChanged,
            label = { Text(stringResource(R.string.common_username)) },
            singleLine = true,
            keyboardOptions = KeyboardOptions(
                keyboardType = KeyboardType.Text,
                imeAction = ImeAction.Next
            ),
            modifier = Modifier.fillMaxWidth().semantics { contentType = ContentType.NewUsername },
            enabled = !uiState.isLoading
        )

        Spacer(modifier = Modifier.height(12.dp))

        OutlinedTextField(
            value = uiState.email,
            onValueChange = viewModel::onEmailChanged,
            label = { Text(stringResource(R.string.auth_register_email_optional)) },
            singleLine = true,
            keyboardOptions = KeyboardOptions(
                keyboardType = KeyboardType.Email,
                imeAction = ImeAction.Next
            ),
            modifier = Modifier.fillMaxWidth().semantics { contentType = ContentType.EmailAddress },
            enabled = !uiState.isLoading
        )

        Spacer(modifier = Modifier.height(12.dp))

        OutlinedTextField(
            value = uiState.displayName,
            onValueChange = viewModel::onDisplayNameChanged,
            label = { Text(stringResource(R.string.auth_register_display_name_optional)) },
            singleLine = true,
            keyboardOptions = KeyboardOptions(
                keyboardType = KeyboardType.Text,
                imeAction = ImeAction.Next
            ),
            modifier = Modifier.fillMaxWidth(),
            enabled = !uiState.isLoading
        )

        Spacer(modifier = Modifier.height(12.dp))

        OutlinedTextField(
            value = uiState.password,
            onValueChange = viewModel::onPasswordChanged,
            label = { Text(stringResource(R.string.auth_register_password)) },
            supportingText = { Text(stringResource(R.string.auth_register_password_hint)) },
            singleLine = true,
            visualTransformation = PasswordVisualTransformation(),
            keyboardOptions = KeyboardOptions(
                keyboardType = KeyboardType.Password,
                imeAction = ImeAction.Done
            ),
            keyboardActions = KeyboardActions(
                onDone = { viewModel.onRegisterClicked() }
            ),
            modifier = Modifier.fillMaxWidth().semantics { contentType = ContentType.NewPassword },
            enabled = !uiState.isLoading
        )

        uiState.errorRes?.let { errorRes ->
            Spacer(modifier = Modifier.height(8.dp))

            Text(
                text = stringResource(errorRes),
                color = MaterialTheme.colorScheme.error,
                style = MaterialTheme.typography.bodySmall
            )
        }

        Spacer(modifier = Modifier.height(24.dp))

        Button(
            onClick = {
                // The typed values leave the form with the request: password managers are asked before that.
                autofill?.commit()
                viewModel.onRegisterClicked()
            },
            modifier = Modifier.fillMaxWidth(),
            enabled = !uiState.isLoading
        ) {
            if (uiState.isLoading) {
                CircularProgressIndicator(
                    modifier = Modifier.size(20.dp),
                    strokeWidth = 2.dp,
                    color = MaterialTheme.colorScheme.onPrimary
                )
                Spacer(modifier = Modifier.width(8.dp))
            }
            Text(stringResource(R.string.auth_register_submit))
        }

        Spacer(modifier = Modifier.height(12.dp))

        TextButton(onClick = onNavigateToLogin) {
            Text(stringResource(R.string.auth_register_login_link))
        }
    }
}
