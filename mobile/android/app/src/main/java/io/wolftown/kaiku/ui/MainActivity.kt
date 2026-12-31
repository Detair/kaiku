package io.wolftown.kaiku.ui

import androidx.lifecycle.Lifecycle
import androidx.lifecycle.lifecycleScope
import androidx.lifecycle.repeatOnLifecycle
import io.wolftown.kaiku.data.call.CallController
import io.wolftown.kaiku.data.call.CallState
import io.wolftown.kaiku.ui.call.CallIntents
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch

import android.content.Intent
import android.os.Bundle
import android.widget.Toast
import io.wolftown.kaiku.BuildConfig
import io.wolftown.kaiku.R
import io.wolftown.kaiku.domain.normalizeServerAddress
import androidx.activity.compose.setContent
import androidx.activity.enableEdgeToEdge
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.material3.Surface
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.ui.Modifier
import androidx.fragment.app.FragmentActivity
import androidx.navigation.compose.rememberNavController
import dagger.hilt.android.AndroidEntryPoint
import io.wolftown.kaiku.data.keydevice.KeyDeviceRepository
import io.wolftown.kaiku.data.keydevice.AppEntry
import io.wolftown.kaiku.data.keydevice.KeyDeviceState
import io.wolftown.kaiku.data.local.AuthSession
import io.wolftown.kaiku.data.local.AuthState
import io.wolftown.kaiku.data.local.TokenStorage
import io.wolftown.kaiku.data.ws.RealtimeConnectionManager
import io.wolftown.kaiku.navigation.DeepLinks
import io.wolftown.kaiku.navigation.PendingSetupLinks
import io.wolftown.kaiku.navigation.SetupLinks
import io.wolftown.kaiku.navigation.PendingNavigation
import io.wolftown.kaiku.push.AndroidNotificationPresenter
import io.wolftown.kaiku.ui.auth.PendingOidcCallback
import io.wolftown.kaiku.ui.auth.OidcHandler
import io.wolftown.kaiku.ui.shared.KaikuTheme
import io.wolftown.kaiku.ui.shared.LocalServerBaseUrl
import io.wolftown.kaiku.data.auth.KeyStorageGate
import io.wolftown.kaiku.data.auth.OwedWriter
import io.wolftown.kaiku.ui.auth.KeyStorageUnreadable
import io.wolftown.kaiku.ui.auth.StorageGateRetry
import io.wolftown.kaiku.ui.auth.setup.SetupOwner
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import java.time.Instant
import javax.inject.Inject

@AndroidEntryPoint
/**
 * A [FragmentActivity] (still a ComponentActivity) so that `BiometricPrompt`
 * can host the screen-lock confirmation for the approval key (L2-A2).
 */
class MainActivity : FragmentActivity() {

    @Inject
    lateinit var oidcHandler: OidcHandler

    @Inject
    lateinit var authState: AuthState

    @Inject
    lateinit var tokenStorage: TokenStorage

    @Inject
    lateinit var realtimeConnectionManager: RealtimeConnectionManager

    @Inject
    lateinit var pendingNavigation: PendingNavigation

    @Inject
    lateinit var keyDevices: KeyDeviceRepository

    @Inject
    lateinit var callController: CallController

    @Inject
    lateinit var keyStorage: KeyStorageGate

    @Inject
    lateinit var owedWriter: OwedWriter

    @Inject
    lateinit var setupOwner: SetupOwner

    @Inject
    lateinit var wakeDeferral: io.wolftown.kaiku.push.WakeDeferral

    @Inject
    lateinit var wakeEnqueuer: io.wolftown.kaiku.push.WakeWorkEnqueuer

    /** A route the running app should open next (the B.4 renewal prompt). */
    private val pendingRoute = MutableStateFlow<String?>(null)

    private val renewalGate = io.wolftown.kaiku.data.auth.RenewalGate()

    override fun onCreate(savedInstanceState: Bundle?) {
        enableEdgeToEdge()
        super.onCreate(savedInstanceState)
        // What the phone has saved about its key cannot be read right now: nothing is decided on it
        // (no stored session is restored, no setup starts); the person can try again.
        if (keyStorage.unreadable()) {
            // A setup link that opened the app is kept (in memory) for after a successful "Try again".
            if (savedInstanceState == null && PendingSetupLinks.keep(intent?.data?.toString())) intent.data = null
            setContent {
                // Why it is closed can change at "Try again" (read again, or a write still fails).
                var problem by remember { mutableStateOf(keyStorage.problem()) }
                val scope = rememberCoroutineScope()
                val retry = remember {
                    StorageGateRetry(
                        retry = keyStorage::retry,
                        onOpen = ::recreate,
                        onClosed = { problem = keyStorage.problem() },
                    )
                }
                LaunchedEffect(Unit) {
                    for (ms in KeyStorageGate.RETRY_AFTER_MS) {
                        delay(ms)
                        retry.attempt()
                    }
                }
                KeyStorageUnreadable(problem, working = retry.running, onRetry = { scope.launch { retry.attempt() } })
            }
            return
        }
        authState.initialize(tokenStorage)
        // Message wakes kept while the key storage could not be read go to the account signed in now.
        wakeDeferral.release(wakeEnqueuer::enqueueHeld)
        // A link kept while the app could not start is judged like one opened now.
        PendingSetupLinks.releaseKept(setupOwner::offer)
        // On recreation (rotation, theme change, process restore) getIntent() is the
        // original launch intent; handling it again would replay a consumed link.
        if (savedInstanceState == null) handleIntent(intent)

        val startDestination = resolveStartDestination()
        // After the start destination: reading the stored session may have found a damaged store.
        if (tokenStorage.consumeStorageResetNotice()) {
            Toast.makeText(this, R.string.auth_storage_reset, Toast.LENGTH_LONG).show()
        }
        val appVersion = packageManager.getPackageInfo(packageName, 0).versionName ?: ""

        openCallScreenWhenRinging()

        setContent {
            KaikuApp(
                startDestination = startDestination,
                authState = authState,
                appVersion = appVersion,
                serverBaseUrl = tokenStorage::getServerUrl,
                appEntry = keyDevices.entry,
                pendingRoute = pendingRoute,
                onPendingRouteConsumed = { pendingRoute.value = null },
            )
        }
    }

    /**
     * While the app is open, a ring opens the call screen right away (also
     * when notifications are off, so the call can still be answered).
     */
    private fun openCallScreenWhenRinging() {
        // Outside the lifecycle loop: after Back from a ring the app stays open, the ring
        // does not reopen the call screen (only a new call does).
        var opened: String? = null
        lifecycleScope.launch {
            repeatOnLifecycle(Lifecycle.State.STARTED) {
                callController.state.collect { call ->
                    if (call is CallState.Incoming && call.callId != opened) {
                        opened = call.callId
                        startActivity(CallIntents.screen(this@MainActivity))
                    }
                }
            }
        }
    }

    override fun onStart() {
        super.onStart()
        // Reconnect right away when returning to the app instead of waiting out the backoff.
        realtimeConnectionManager.onAppForeground()
        checkRenewal()
    }

    /**
     * B.4 renewal (coordinator call 5): a key device asks "Confirm it's you to
     * stay signed in" at a normal app open in the last 7 days before the 90-day
     * cap, at most once a day, never when opened from a notification or a call.
     */
    private fun checkRenewal() {
        val now = Instant.now()
        val prompt = renewalGate.shouldPrompt(now, keyDevices.sessionCap(), keyDevices.lastRenewalPromptAt())
        if (keyDevices.current() !is KeyDeviceState.Active) return
        if (prompt) {
            // If the time does not reach storage the prompt comes once more at the next open; nothing else depends on it.
            keyDevices.record.value?.let { keyDevices.markRenewalPrompted(it, now) }
            pendingRoute.value = CONFIRM_RENEW_ROUTE
        }
    }

    override fun onStop() {
        super.onStop()
        renewalGate.onStopped()
        // In the background the app can end at any time.
        owedWriter.now()
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        // While the key storage cannot be read a setup link is only kept: it is judged once the
        // storage was read again ("Try again"), like the link that opened the app.
        if (keyStorage.unreadable()) {
            if (PendingSetupLinks.keep(intent.data?.toString())) intent.data = null
            return
        }
        handleIntent(intent)
    }

    /**
     * Routes a deep link. An OIDC callback (`kaiku://auth/callback`) goes, in
     * memory only, to the sign-in screen that started the flow and holds its
     * verifier ([PendingOidcCallback]); it never carries tokens (C27). While no provider sign-in
     * waits it is dropped.
     */
    private fun handleIntent(intent: Intent?) {
        // Recorded before the consumed link is stripped below: no renewal prompt after a notification tap.
        renewalGate.onIntent(
            intent?.hasExtra(AndroidNotificationPresenter.EXTRA_USER_ID) == true || intent?.data != null,
        )
        val uri = intent?.data ?: return
        if (oidcHandler.isOidcCallback(uri)) {
            // Signed in, no sign-in can be waiting: the link is dropped, not kept for a later one.
            if (authState.session.value !is AuthSession.LoggedIn) PendingOidcCallback.post(uri)
            // Strip the consumed link so a recreation never replays it.
            intent.data = null
            return
        }
        // A setup link (kaiku://setup/v1 or the https App Link, L2-A15); its token stays in memory.
        SetupLinks.parse(uri.toString())?.let {
            // The setup owner judges it against what is stored: noted on the setup's screen, or
            // handed to the setup screen.
            PendingSetupLinks.deliver(it, setupOwner::offer)
            intent.data = null
            return
        }
        // A security notification (C28) opens the security log once signed in.
        if (DeepLinks.isSecurity(uri.toString())) {
            pendingRoute.value = SECURITY_LOG_ROUTE
            intent.data = null
            return
        }
        DeepLinks.parseChannelId(uri.toString())?.let {
            // A notification tap names the account it was posted for; other links
            // belong to whoever is signed in now.
            val tag = intent.getStringExtra(AndroidNotificationPresenter.EXTRA_USER_ID)
                ?: authState.currentUserId.value
            pendingNavigation.post(it, tag)
            // Strip the consumed link so it cannot be handled twice.
            intent.data = null
            intent.removeExtra(AndroidNotificationPresenter.EXTRA_USER_ID)
        }
    }

    /**
     * The initial navigation destination: the phone's entry ([io.wolftown.kaiku.data.keydevice.appEntry]).
     * A key device outlives its session and signs in again with its screen lock; a stored setup
     * that has not finished resumes its wait; without a saved server the sign-in
     * starts on the built-in default one, and only a build without a default asks for the address.
     */
    private fun resolveStartDestination(): String {
        val saved = tokenStorage.getServerUrl()
        val default = normalizeServerAddress(BuildConfig.DEFAULT_SERVER_URL).getOrNull()
        val entry = keyDevices.entry(hasServer = saved != null || default != null)
        if (entry == AppEntry.SIGN_IN && saved == null && default != null && !tokenStorage.saveServerUrl(default)) {
            // Nothing can be signed in to without an address: the address screen (with the default
            // filled in) saves it again.
            Toast.makeText(this, R.string.auth_server_not_saved, Toast.LENGTH_LONG).show()
            return "server_url"
        }
        return entryRoute(entry) ?: "login"
    }
}

/**
 * Root composable. [serverBaseUrl] reads the configured server URL; it is
 * re-read whenever the login state changes (the URL is saved before login)
 * and provided as [LocalServerBaseUrl] so screens can resolve the relative
 * image URLs the server sends.
 */
@Composable
fun KaikuApp(
    authState: AuthState,
    startDestination: String = "server_url",
    appVersion: String = "",
    serverBaseUrl: () -> String? = { null },
    appEntry: StateFlow<AppEntry> = MutableStateFlow(AppEntry.SIGN_IN),
    pendingRoute: StateFlow<String?> = MutableStateFlow(null),
    onPendingRouteConsumed: () -> Unit = {},
) {
    val isLoggedIn by authState.isLoggedIn.collectAsState()
    val baseUrl = remember(isLoggedIn) { serverBaseUrl() }

    CompositionLocalProvider(LocalServerBaseUrl provides baseUrl) {
        KaikuTheme(darkTheme = true) {
            Surface(
                modifier = Modifier.fillMaxSize(),
                color = MaterialTheme.colorScheme.background,
            ) {
                val navController = rememberNavController()
                KaikuNavGraph(
                    navController = navController,
                    startDestination = startDestination,
                    authState = authState,
                    appVersion = appVersion,
                    appEntry = appEntry,
                    pendingRoute = pendingRoute,
                    onPendingRouteConsumed = onPendingRouteConsumed,
                )
            }
        }
    }
}
