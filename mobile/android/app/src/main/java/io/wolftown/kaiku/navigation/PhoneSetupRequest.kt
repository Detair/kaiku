package io.wolftown.kaiku.navigation

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/**
 * "Set this phone up again" was carried out: once the app is back at the sign-in, the scanner for
 * setup codes opens. A sign-in, or a setup opened another way, settles it too. In memory only.
 */
object PhoneSetupRequest {
    private val _pending = MutableStateFlow(false)
    val pending: StateFlow<Boolean> = _pending.asStateFlow()

    fun post() { _pending.value = true }

    fun done() { _pending.value = false }
}
