package io.wolftown.kaiku.ui.shared

import androidx.annotation.StringRes
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.res.stringResource
import androidx.hilt.navigation.compose.hiltViewModel
import androidx.lifecycle.ViewModel
import dagger.hilt.android.lifecycle.HiltViewModel
import io.wolftown.kaiku.R
import io.wolftown.kaiku.data.keydevice.KeyInvalidation
import io.wolftown.kaiku.data.keydevice.SetUpAgain
import io.wolftown.kaiku.di.AuthCoroutineScope
import io.wolftown.kaiku.navigation.PhoneSetupRequest
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import javax.inject.Inject

data class SetUpAgainUi(val working: Boolean = false, @StringRes val error: Int? = null)

/** "Set this phone up again" ([KeyInvalidation.setUpAgain]), started only by the person in its dialog. */
@HiltViewModel
class SetUpAgainViewModel @Inject constructor(
    private val invalidation: KeyInvalidation,
    /** It signs the app out, which closes the screen that started it. */
    @AuthCoroutineScope private val appScope: CoroutineScope,
) : ViewModel() {
    private val _ui = MutableStateFlow(SetUpAgainUi())
    val ui: StateFlow<SetUpAgainUi> = _ui.asStateFlow()

    /** Only where it can work: this phone's key can be removed from the account without a signature. */
    val offered: Boolean get() = invalidation.canSetUpAgain()

    /** Removed at the server, but not deleted here yet: said, with the button, wherever the person is now. */
    val deletionOwed: Boolean get() = invalidation.deletionOwed()

    fun confirmed() {
        if (_ui.value.working) return
        _ui.value = SetUpAgainUi(working = true)
        appScope.launch {
            val r = invalidation.setUpAgain()
            if (r == SetUpAgain.DONE) PhoneSetupRequest.post()
            _ui.update { SetUpAgainUi(error = setUpAgainText(r)) }
        }
    }
}

@StringRes
internal fun setUpAgainText(r: SetUpAgain): Int? = when (r) {
    SetUpAgain.DONE -> null
    SetUpAgain.KEY_FOUND -> R.string.security_set_up_again_key_found
    SetUpAgain.NOT_REMOVED -> R.string.security_set_up_again_not_removed
    SetUpAgain.NOT_FORGOTTEN -> R.string.security_set_up_again_not_deleted
    SetUpAgain.NOT_POSSIBLE -> R.string.security_sign_in_failed
}

/**
 * Below a notice [message]: when it says that Android does not find this phone's key, the person's
 * own way on, behind a dialog that says what happens. Nothing for any other message, and nothing
 * where it could not work (signed out, only the key itself could remove this phone). A phone that
 * the server removed and that could not delete its key then is signed out: the screen it lands on
 * says so here, whatever its own [message] is, and the button tries the deletion again.
 */
@Composable
fun SetUpAgainAction(@StringRes message: Int?) {
    val viewModel: SetUpAgainViewModel = hiltViewModel()
    val ui by viewModel.ui.collectAsState()
    val deletionOwed = viewModel.deletionOwed
    if (message != R.string.security_key_missing && !deletionOwed) return
    var asking by remember { mutableStateOf(false) }
    if (!viewModel.offered && !ui.working && ui.error == null) return

    val error = ui.error ?: R.string.security_set_up_again_not_deleted.takeIf { deletionOwed && !ui.working }
    error?.let { KeyNotice(stringResource(it), warning = true) }
    KeySecondaryButton(stringResource(R.string.security_set_up_again), onClick = { asking = true }, enabled = !ui.working)
    if (asking) {
        AlertDialog(
            onDismissRequest = { asking = false },
            title = { Text(stringResource(R.string.security_set_up_again_title)) },
            text = { Text(stringResource(R.string.security_set_up_again_explain)) },
            confirmButton = {
                TextButton(onClick = {
                    asking = false
                    viewModel.confirmed()
                }) { Text(stringResource(R.string.security_set_up_again_confirm)) }
            },
            dismissButton = {
                TextButton(onClick = { asking = false }) { Text(stringResource(R.string.common_cancel)) }
            },
        )
    }
}
