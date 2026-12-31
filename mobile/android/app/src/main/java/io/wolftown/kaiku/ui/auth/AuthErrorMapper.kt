package io.wolftown.kaiku.ui.auth

import androidx.annotation.StringRes
import io.ktor.http.HttpStatusCode
import io.wolftown.kaiku.R
import io.wolftown.kaiku.data.api.ApiException
import io.wolftown.kaiku.data.repository.AlreadySignedInException
import io.wolftown.kaiku.data.repository.KeyOnOtherServerException
import io.wolftown.kaiku.data.repository.SessionNotStoredException
import java.io.IOException

/**
 * Maps sign-in failures to user-facing copy by exception type, status and error code (C16).
 * The exception message (which may be server text) is never shown.
 */
object AuthErrorMapper {

    /**
     * C27 password sign-in and its attempt steps. `INVALID_CREDENTIALS` (and any
     * other 401) is F3's one neutral answer, the same text for a wrong password,
     * an unknown user and a closed password path.
     */
    @StringRes
    fun login(e: Throwable): Int {
        if (e is ApiException) {
            when {
                e.normalizedCode == "ACCOUNT_BANNED" -> return R.string.auth_login_banned
                e.normalizedCode == "AUTH_METHOD_DISABLED" -> return R.string.auth_login_method_off
                e.normalizedCode == "INVALID_MFA" -> return R.string.auth_login_mfa_invalid
                e.normalizedCode == "TOTP_UNAVAILABLE" -> return R.string.auth_totp_unavailable
                e.normalizedCode == "CLIENT_OUTDATED" -> return R.string.auth_login_client_outdated
                e.normalizedCode == "INVALID_CREDENTIALS" || e.status == HttpStatusCode.Unauthorized ->
                    return R.string.auth_login_invalid_credentials
            }
        }
        return common(e) ?: R.string.auth_login_failed
    }

    @StringRes
    fun register(e: Throwable): Int {
        if (e is ApiException) {
            when (e.normalizedCode) {
                "USER_EXISTS" -> return R.string.auth_register_username_taken
                "EMAIL_TAKEN" -> return R.string.auth_register_email_taken
                "REGISTRATION_DISABLED" -> return R.string.auth_register_closed
                "AUTH_METHOD_DISABLED" -> return R.string.auth_register_method_off
                "SETUP_CODE_REQUIRED" -> return R.string.auth_register_setup_code_needed
                "PASSWORD_REJECTED" -> return passwordRejected(e.fields.reason)
                "VALIDATION_ERROR" -> return R.string.auth_register_check_fields
                "REGISTRATION_TICKET_INVALID" -> return R.string.auth_register_ticket_expired
            }
        }
        return common(e) ?: R.string.auth_register_failed
    }

    /** Why the server refused a new password (`PASSWORD_REJECTED {reason}`). */
    @StringRes
    private fun passwordRejected(reason: String?): Int = when (reason) {
        "length" -> R.string.security_password_rejected_length
        "breached" -> R.string.security_password_rejected_breached
        "context" -> R.string.security_password_rejected_context
        else -> R.string.security_password_rejected_generic
    }

    /** The SSO start and its code exchange; the exchange's 401 is F3's neutral answer too. */
    @StringRes
    fun oidc(e: Throwable): Int {
        if (e is ApiException) {
            when {
                e.normalizedCode == "ACCOUNT_BANNED" -> return R.string.auth_login_banned
                e.normalizedCode == "CLIENT_OUTDATED" || e.normalizedCode == "OIDC_CLIENT_OUTDATED" ->
                    return R.string.auth_login_client_outdated
                e.normalizedCode == "OIDC_ACCOUNT_NOT_FOUND" -> return R.string.auth_sso_account_not_found
                e.normalizedCode == "AUTH_METHOD_DISABLED" -> return R.string.auth_login_method_off
                e.normalizedCode == "INVALID_CREDENTIALS" || e.status == HttpStatusCode.Unauthorized ->
                    return R.string.auth_login_invalid_credentials
            }
        }
        return common(e) ?: R.string.auth_login_sso_failed
    }

    /** Failures that read the same in every flow, or null when the flow's own fallback applies. */
    @StringRes
    private fun common(e: Throwable): Int? = when {
        e is AlreadySignedInException -> R.string.auth_login_already_signed_in
        e is KeyOnOtherServerException -> R.string.auth_key_on_other_server
        e is SessionNotStoredException -> R.string.auth_login_not_saved
        // C22: a feature the server operator turned off (404/400).
        e is ApiException && e.normalizedCode == "FEATURE_DISABLED" -> R.string.errors_feature_disabled
        e is ApiException && e.status == HttpStatusCode.TooManyRequests -> R.string.errors_rate_limited
        e is ApiException && e.status.value >= 500 -> R.string.errors_server
        e is IOException -> R.string.errors_network
        else -> null
    }
}
