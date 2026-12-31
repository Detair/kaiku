package io.wolftown.kaiku.ui.settings.security

import androidx.annotation.StringRes
import androidx.fragment.app.FragmentActivity
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dagger.hilt.android.lifecycle.HiltViewModel
import io.wolftown.kaiku.R
import io.wolftown.kaiku.approval.StepUpOutcome
import io.wolftown.kaiku.approval.UvClass
import io.wolftown.kaiku.data.api.ApiException
import io.wolftown.kaiku.data.api.ApprovalApi
import io.wolftown.kaiku.data.api.DmApi
import io.wolftown.kaiku.data.api.SecurityApi
import io.wolftown.kaiku.data.auth.AccountStepUp
import io.wolftown.kaiku.data.auth.KeyDeviceSignOut
import io.wolftown.kaiku.data.keydevice.KeyDeviceRepository
import io.wolftown.kaiku.data.keydevice.KeyDeviceState
import io.wolftown.kaiku.data.local.AuthState
import io.wolftown.kaiku.domain.model.DmConversation
import io.wolftown.kaiku.domain.model.KeyDevice
import io.wolftown.kaiku.domain.model.KeyDeviceStatus
import io.wolftown.kaiku.domain.model.MeSecurity
import io.wolftown.kaiku.domain.model.SessionItem
import io.wolftown.kaiku.domain.model.StepUpAction
import io.wolftown.kaiku.ui.approval.canAddPhone
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import java.io.IOException
import javax.inject.Inject
import kotlin.coroutines.cancellation.CancellationException

/** Someone from the person's DMs who can be named recovery contact (never the system account). */
data class ContactCandidate(val userId: String, val username: String, val displayName: String)

data class SecuritySettingsUi(
    val loading: Boolean = true,
    /** Probation (B.4): everything shown, nothing changeable. */
    val readOnly: Boolean = true,
    val me: MeSecurity? = null,
    val isKeyDevice: Boolean = false,
    val thisPhoneUv: UvClass? = null,
    val keyDevices: List<KeyDevice> = emptyList(),
    val sessions: List<SessionItem> = emptyList(),
    val canAddPhone: Boolean = false,
    /** Shown once, inside SecureScreen, until "I've written them down". */
    val newRecoveryCodes: List<String>? = null,
    @StringRes val message: Int? = null,
    /** After an authenticator change (ASVS 7.4.3). */
    val offerSignOutOthers: Boolean = false,
    val working: Boolean = false,
    val signedOut: Boolean = false,
) {
    /** The "read only" notice needs the loaded session: before that (or after a failed load) nothing is known. */
    val showsReadOnlyNotice: Boolean get() = readOnly && me != null

    override fun toString(): String =
        "SecuritySettingsUi(readOnly=$readOnly, keyDevices=${keyDevices.size}, sessions=${sessions.size}, " +
            "newRecoveryCodes=${newRecoveryCodes?.size}, message=$message)"
}

/**
 * Security settings (Task B11). Every change goes through a step-up for exactly
 * its action and target, with the key on the key phone or else a passkey
 * ([AccountStepUp]); one change runs at a time. Password and TOTP are
 * shown read-only (coordinator call 3: managed on web/desktop with a passkey).
 */
@HiltViewModel
class SecuritySettingsViewModel internal constructor(
    private val securityApi: SecurityApi,
    private val approvalApi: ApprovalApi,
    private val stepUp: AccountStepUp,
    private val keyDevices: KeyDeviceRepository,
    private val signOut: KeyDeviceSignOut,
    private val dms: suspend () -> List<DmConversation>,
    private val me: () -> String?,
) : ViewModel() {

    @Inject
    constructor(
        securityApi: SecurityApi,
        approvalApi: ApprovalApi,
        stepUp: AccountStepUp,
        keyDevices: KeyDeviceRepository,
        signOut: KeyDeviceSignOut,
        dmApi: DmApi,
        authState: AuthState,
    ) : this(securityApi, approvalApi, stepUp, keyDevices, signOut, dmApi::getDms, { authState.currentUserId.value })

    private val _ui = MutableStateFlow(SecuritySettingsUi())
    val ui: StateFlow<SecuritySettingsUi> = _ui.asStateFlow()

    fun load() {
        viewModelScope.launch {
            try {
                val m = securityApi.meSecurity()
                val devices = approvalApi.keyDevices().filter { it.state != KeyDeviceStatus.REVOKED }
                val sessions = securityApi.sessions()
                val isKey = keyDevices.current() is KeyDeviceState.Active
                _ui.update {
                    it.copy(
                        loading = false,
                        readOnly = m.session?.assurance != "full",
                        me = m,
                        isKeyDevice = isKey,
                        thisPhoneUv = keyDevices.local()?.uvClass,
                        keyDevices = devices.sortedByDescending { d -> d.isCurrent },
                        sessions = sessions,
                        canAddPhone = canAddPhone(m.mayApprove, isKey),
                    )
                }
            } catch (c: CancellationException) {
                throw c
            } catch (e: Exception) {
                _ui.update { it.copy(loading = false, message = errorFor(e)) }
            }
        }
    }

    /** "Try again" after a failed load: the screen shows only the spinner until it is known. */
    fun reload() {
        _ui.update { it.copy(loading = true, message = null) }
        load()
    }

    /** Runs [block] after a step-up for ([action], [target]); probation and refusals become messages. */
    private fun guarded(
        activity: FragmentActivity,
        action: StepUpAction,
        target: String,
        authenticatorChange: Boolean = false,
        block: suspend () -> Unit,
    ) {
        if (_ui.value.working) return
        if (_ui.value.readOnly) {
            _ui.update { it.copy(message = R.string.security_probation_read_only) }
            return
        }
        _ui.update { it.copy(working = true, message = null) }
        viewModelScope.launch {
            when (val out = stepUp.stepUp(activity, action, target)) {
                is StepUpOutcome.Granted -> try {
                    block()
                    _ui.update { it.copy(working = false, offerSignOutOthers = authenticatorChange || it.offerSignOutOthers) }
                    load()
                } catch (c: CancellationException) {
                    throw c
                } catch (e: Exception) {
                    _ui.update { it.copy(working = false, message = errorFor(e)) }
                }
                StepUpOutcome.Cancelled -> _ui.update { it.copy(working = false) }
                StepUpOutcome.ProbationSession -> _ui.update { it.copy(working = false, message = R.string.security_probation_read_only) }
                StepUpOutcome.NotKeyDevice -> _ui.update { it.copy(working = false, message = R.string.security_step_up_none) }
                is StepUpOutcome.Failed -> _ui.update { it.copy(working = false, message = failedText(out.code)) }
            }
        }
    }

    fun removeKeyDevice(activity: FragmentActivity, d: KeyDevice) =
        guarded(activity, StepUpAction.KEY_DEVICE_REMOVE, d.id, authenticatorChange = true) {
            approvalApi.removeKeyDevice(d.id)
        }

    /** A key device's session row is "Remove device"; any other is "End". */
    fun endSession(activity: FragmentActivity, s: SessionItem) {
        val a = s.authenticator
        if (a != null && a.type == "key_device") {
            guarded(activity, StepUpAction.KEY_DEVICE_REMOVE, a.id, authenticatorChange = true) {
                approvalApi.removeKeyDevice(a.id)
            }
        } else {
            guarded(activity, StepUpAction.SESSIONS_END, s.id) { securityApi.endSession(s.id) }
        }
    }

    fun endOtherSessions(activity: FragmentActivity) =
        guarded(activity, StepUpAction.SESSIONS_END, "others") {
            securityApi.endOtherSessions()
            _ui.update { it.copy(offerSignOutOthers = false) }
        }

    fun confirmSignOutOthers(activity: FragmentActivity) {
        _ui.update { it.copy(offerSignOutOthers = false) }
        endOtherSessions(activity)
    }

    fun dismissSignOutOthers() = _ui.update { it.copy(offerSignOutOthers = false) }

    fun createRecoveryCodes(activity: FragmentActivity) =
        guarded(activity, StepUpAction.RECOVERY_CODES_CREATE, "") {
            val codes = securityApi.createRecoveryCodes()
            _ui.update { it.copy(newRecoveryCodes = codes) }
        }

    fun acknowledgeRecoveryCodes() = _ui.update { it.copy(newRecoveryCodes = null) }

    /** People from the DMs, never the system account or oneself. */
    suspend fun contactCandidates(): List<ContactCandidate> {
        val self = me()
        return try {
            dms().flatMap { it.participants }
                .filter { !it.isSystem && it.userId != self }
                .distinctBy { it.userId }
                .map { ContactCandidate(it.userId, it.username, it.displayName) }
        } catch (c: CancellationException) {
            throw c
        } catch (_: Exception) {
            emptyList()
        }
    }

    fun setRecoveryContact(activity: FragmentActivity, c: ContactCandidate) =
        guarded(activity, StepUpAction.RECOVERY_CONTACT_SET, c.userId) {
            securityApi.setRecoveryContact(c.userId)
        }

    fun removeRecoveryContact(activity: FragmentActivity) =
        guarded(activity, StepUpAction.RECOVERY_CONTACT_SET, "") { securityApi.removeRecoveryContact() }

    fun signOut() {
        if (_ui.value.working) return
        _ui.update { it.copy(working = true, message = null) }
        viewModelScope.launch {
            try {
                signOut.signOut()
                _ui.update { it.copy(working = false, signedOut = true) }
            } catch (c: CancellationException) {
                throw c
            } catch (e: Exception) {
                _ui.update { it.copy(working = false, message = errorFor(e)) }
            }
        }
    }

    /** Needs a full session on the key phone (the removal is a `key_device.remove` step-up). */
    fun signOutAndRemovePhone(activity: FragmentActivity) {
        if (_ui.value.working) return
        if (_ui.value.readOnly) {
            _ui.update { it.copy(message = R.string.security_probation_read_only) }
            return
        }
        _ui.update { it.copy(working = true, message = null) }
        viewModelScope.launch {
            val out = try {
                signOut.signOutAndRemovePhone(activity)
            } catch (c: CancellationException) {
                throw c
            } catch (e: Exception) {
                _ui.update { it.copy(working = false, message = errorFor(e)) }
                return@launch
            }
            _ui.update {
                when (out) {
                    is StepUpOutcome.Granted -> it.copy(working = false, signedOut = true)
                    StepUpOutcome.Cancelled -> it.copy(working = false)
                    StepUpOutcome.ProbationSession -> it.copy(working = false, message = R.string.security_probation_read_only)
                    StepUpOutcome.NotKeyDevice -> it.copy(working = false, message = R.string.issuer_key_phone_required)
                    is StepUpOutcome.Failed -> it.copy(working = false, message = failedText(out.code))
                }
            }
        }
    }

    @StringRes
    private fun failedText(code: String): Int = when (code) {
        "LAST_STRONG_AUTHENTICATOR" -> R.string.security_last_strong
        "AUTHENTICATOR_TOO_NEW" -> R.string.security_authenticator_too_new
        "NETWORK" -> R.string.security_network_error
        "KEY_INVALIDATED" -> R.string.security_key_invalidated
        "KEY_MISSING" -> R.string.security_key_missing
        "CHALLENGE_EXPIRED" -> R.string.security_check_clock
        // The confirmation prompt stayed open past its challenge: nothing changed, a retry asks anew.
        "APPROVAL_EXPIRED" -> R.string.security_took_too_long
        // A passkey request for another website than this server was stopped (as on sign-in).
        "PASSKEY_WRONG_SERVER" -> R.string.passkeys_error_wrong_server
        else -> R.string.security_sign_in_failed
    }

    fun clearMessage() = _ui.update { it.copy(message = null) }

    @StringRes
    private fun errorFor(e: Exception): Int = when (e) {
        is ApiException -> when (e.normalizedCode) {
            "LAST_STRONG_AUTHENTICATOR" -> R.string.security_last_strong
            "AUTHENTICATOR_TOO_NEW" -> R.string.security_authenticator_too_new
            "RECOVERY_CONTACT_INVALID" -> R.string.security_contact_invalid
            "FULL_SESSION_REQUIRED" -> R.string.security_probation_read_only
            "TOO_MANY_ATTEMPTS" -> R.string.errors_rate_limited
            else -> R.string.security_sign_in_failed
        }
        is IOException -> R.string.security_network_error
        else -> R.string.security_sign_in_failed
    }
}
