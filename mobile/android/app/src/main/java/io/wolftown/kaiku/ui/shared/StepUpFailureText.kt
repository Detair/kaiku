package io.wolftown.kaiku.ui.shared

import androidx.annotation.StringRes
import io.wolftown.kaiku.R

/**
 * What every screen says when confirming with this phone's key gave no grant; [code] is the
 * `StepUpOutcome.Failed` code. A cause the person can do something about is named.
 */
@StringRes
internal fun stepUpFailedText(code: String): Int = when (code) {
    "KEY_MISSING" -> R.string.security_key_missing
    "CHALLENGE_EXPIRED" -> R.string.security_check_clock
    "KEY_INVALIDATED" -> R.string.security_key_invalidated
    "UV_LOCKED_OUT" -> R.string.security_locked_out
    "NETWORK" -> R.string.security_network_error
    // The confirmation prompt stayed open past its challenge: nothing changed, a retry asks anew.
    "APPROVAL_EXPIRED", "TOOK_TOO_LONG" -> R.string.security_took_too_long
    // A passkey request for another website than this server was stopped (as on sign-in).
    "PASSKEY_WRONG_SERVER" -> R.string.passkeys_error_wrong_server
    else -> R.string.security_sign_in_failed
}
