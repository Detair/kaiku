package io.wolftown.kaiku.ui.auth

import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import io.wolftown.kaiku.R
import io.wolftown.kaiku.data.auth.KeyStorageProblem
import io.wolftown.kaiku.data.auth.keyStorageTexts
import io.wolftown.kaiku.ui.shared.KaikuTheme
import io.wolftown.kaiku.ui.shared.KeyBody
import io.wolftown.kaiku.ui.shared.KeyNotice
import io.wolftown.kaiku.ui.shared.KeyPrimaryButton
import io.wolftown.kaiku.ui.shared.KeyScreen
import io.wolftown.kaiku.ui.shared.KeyTitle
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext

/**
 * Shown instead of the app while what the phone has saved about its key cannot be read, or a write
 * of it did not reach storage ([problem]): the app decides nothing then (it neither treats the
 * phone as having no key nor opens a stored sign-in).
 */
@Composable
fun KeyStorageUnreadable(problem: KeyStorageProblem, working: Boolean = false, onRetry: () -> Unit) {
    val texts = keyStorageTexts(problem)
    KaikuTheme(darkTheme = true) {
        Surface(modifier = Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.background) {
            KeyScreen {
                KeyTitle(stringResource(R.string.app_name))
                KeyNotice(stringResource(texts.notice), warning = true)
                KeyPrimaryButton(stringResource(texts.button), onClick = onRetry, working = working)
                texts.lastResort?.let { KeyBody(stringResource(it), secondary = true) }
            }
        }
    }
}

/**
 * The tries to open the closed app again: the button's and those the screen makes by itself. One at
 * a time (a tap during another try starts none), off the main thread; [onOpen] runs once at most.
 * Called on the main thread, where [onOpen] and [onClosed] run too.
 */
internal class StorageGateRetry(
    private val retry: () -> Boolean,
    private val onOpen: () -> Unit,
    private val onClosed: () -> Unit,
    private val io: CoroutineDispatcher = Dispatchers.IO,
) {
    /** A try runs, or the app opens already: the button waits. */
    var running by mutableStateOf(false)
        private set
    private var opened = false

    suspend fun attempt() {
        if (running) return
        running = true
        try {
            opened = withContext(io) { retry() }
            if (opened) onOpen() else onClosed()
        } finally {
            running = opened
        }
    }
}
