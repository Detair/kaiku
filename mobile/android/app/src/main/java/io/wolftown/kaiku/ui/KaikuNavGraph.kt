package io.wolftown.kaiku.ui

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.consumeWindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.hilt.navigation.compose.hiltViewModel
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.navigation.NavHostController
import androidx.navigation.compose.NavHost
import androidx.navigation.compose.composable
import androidx.navigation.compose.currentBackStackEntryAsState
import io.wolftown.kaiku.data.keydevice.AppEntry
import io.wolftown.kaiku.data.local.AuthSession
import io.wolftown.kaiku.data.local.AuthState
import io.wolftown.kaiku.navigation.PhoneSetupRequest
import io.wolftown.kaiku.ui.auth.ConfirmItsYouScreen
import io.wolftown.kaiku.domain.ScanMode
import io.wolftown.kaiku.navigation.ScanHandoff
import io.wolftown.kaiku.ui.scan.ScanScreen
import io.wolftown.kaiku.ui.approval.LoginApprovalScreen
import io.wolftown.kaiku.ui.approval.AddPhoneScreen
import io.wolftown.kaiku.ui.approval.IssuerMode
import io.wolftown.kaiku.ui.settings.security.SecuritySettingsScreen
import io.wolftown.kaiku.ui.security.OpenRequestPrompt
import io.wolftown.kaiku.ui.security.OpenRequestRules
import io.wolftown.kaiku.ui.security.OpenRequestViewModel
import io.wolftown.kaiku.ui.security.SecurityLogScreen
import io.wolftown.kaiku.ui.admin.AdminEntryViewModel
import io.wolftown.kaiku.ui.admin.AdminSetupPhoneScreen
import io.wolftown.kaiku.ui.admin.AdminUserScreen
import io.wolftown.kaiku.ui.admin.AdminUsersScreen
import io.wolftown.kaiku.navigation.PendingSetupLinks
import io.wolftown.kaiku.ui.auth.setup.SetupEntry
import io.wolftown.kaiku.ui.auth.setup.SetupFlowScreen
import io.wolftown.kaiku.ui.auth.setup.SetupPendingScreen
import io.wolftown.kaiku.ui.auth.setup.SetupScanScreen
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import io.wolftown.kaiku.navigation.PendingNavigationRules
import io.wolftown.kaiku.ui.auth.LoginScreen
import io.wolftown.kaiku.ui.auth.RegisterScreen
import io.wolftown.kaiku.ui.auth.ServerUrlScreen
import io.wolftown.kaiku.ui.channel.TextChannelScreen
import io.wolftown.kaiku.ui.dm.DmListScreen
import io.wolftown.kaiku.ui.dm.NewMessageScreen
import io.wolftown.kaiku.ui.home.HomeScreen
import io.wolftown.kaiku.ui.settings.SettingsScreen
import io.wolftown.kaiku.ui.voice.VoiceChannelScreen
import io.wolftown.kaiku.data.voice.statusText
import io.wolftown.kaiku.ui.voice.VoiceEndNoticeBar
import io.wolftown.kaiku.ui.voice.VoiceOverlay
import io.wolftown.kaiku.ui.voice.VoiceOverlayViewModel
import io.wolftown.kaiku.ui.voice.VOICE_ROUTE
import io.wolftown.kaiku.ui.voice.shouldShowVoiceOverlay

@Composable
fun KaikuNavGraph(
    navController: NavHostController,
    startDestination: String,
    authState: AuthState,
    appVersion: String = "",
    appEntry: StateFlow<AppEntry> = MutableStateFlow(AppEntry.SIGN_IN),
    pendingRoute: StateFlow<String?> = MutableStateFlow(null),
    onPendingRouteConsumed: () -> Unit = {},
    pendingNavigationViewModel: PendingNavigationViewModel = hiltViewModel()
) {
    val entry by appEntry.collectAsState()
    val nextRoute by pendingRoute.collectAsState()
    val pendingNavigation = pendingNavigationViewModel.pendingNavigation
    val pendingChannelId by pendingNavigation.channelId.collectAsState()
    val currentUserId by authState.currentUserId.collectAsState()
    val isLoggedIn by authState.isLoggedIn.collectAsState()
    val navBackStackEntry by navController.currentBackStackEntryAsState()
    val currentRoute = navBackStackEntry?.destination?.route

    // Auth guard: redirect to login when logged out from an authenticated screen. Also keyed on the
    // route: at a slow start the server can refuse the stored session before the first route is
    // known, and only the route's arrival can then lead away from "home".
    val authRoutes = SIGNED_OUT_ROUTES
    LaunchedEffect(isLoggedIn, currentRoute) {
        // The session itself, not isLoggedIn: that one follows a sign-in a moment later, while
        // the sign-in screen may already have opened "home".
        if (needsSignIn(authState.session.value, currentRoute)) {
            navController.navigate("login") {
                popUpTo(0) { inclusive = true }
            }
        }
    }

    // While signed out the phone's entry decides at every route: a lapsed key device confirms
    // with its screen lock, a stored setup that has not finished keeps its waiting screen whatever
    // led away from it (Back, a redirect, a link).
    LaunchedEffect(isLoggedIn, entry, currentRoute) {
        if (!isLoggedIn) {
            signedOutRedirect(entry, currentRoute)?.let { navController.navigate(it) { popUpTo(0) { inclusive = true } } }
        }
    }

    // A setup code from a link, the scanner or this app's own registration (L2-A15).
    val pendingSetup by PendingSetupLinks.pending.collectAsState()
    var confirming by remember { mutableStateOf(false) }
    LaunchedEffect(pendingSetup, currentRoute, confirming) {
        if (pendingSetup != null && setupLinkOpensOver(currentRoute, confirming)) {
            // One setup screen: the waiting screen, if it is open, gives way to it.
            navController.navigate(SETUP_FLOW_ROUTE) {
                popUpTo(SETUP_PENDING_ROUTE) { inclusive = true }
                launchSingleTop = true
            }
        }
    }

    // "Set this phone up again" removed the phone from the account and signed out: over the sign-in
    // the scanner for setup codes opens.
    val setUpAgain by PhoneSetupRequest.pending.collectAsState()
    LaunchedEffect(setUpAgain, isLoggedIn, entry, currentRoute) {
        if (setUpAgain && setupRequestOver(authState.session.value, currentRoute)) {
            PhoneSetupRequest.done()
        } else if (setUpAgain && opensSetupScanner(isLoggedIn, entry, currentRoute)) {
            PhoneSetupRequest.done()
            navController.navigate(SCAN_SETUP_ROUTE) { launchSingleTop = true }
        }
    }

    // The renewal prompt (B.4) and other routes the activity asks for.
    LaunchedEffect(nextRoute, isLoggedIn, currentRoute) {
        val route = nextRoute ?: return@LaunchedEffect
        // Never on top of a running ceremony (approving, scanning, adding a phone): it waits for it.
        if (isLoggedIn && OpenRequestRules.showOver(currentRoute, authRoutes, CEREMONY_ROUTES, OPEN_REQUEST_ROUTE)) {
            onPendingRouteConsumed()
            navController.navigate(route) { launchSingleTop = true }
        }
    }

    // L2-A10: a waiting or ready account request is shown full screen. It is read again at
    // every foreground and every account change, for that account only (signed out: cleared),
    // and shown over any signed-in screen except a running ceremony.
    val openRequestViewModel: OpenRequestViewModel = hiltViewModel()
    val openRequest by openRequestViewModel.pending.collectAsState()
    val lifecycleOwner = LocalLifecycleOwner.current
    val openRequestAccount = if (isLoggedIn) currentUserId else null
    DisposableEffect(lifecycleOwner, openRequestAccount) {
        openRequestViewModel.refresh(openRequestAccount)
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_START) openRequestViewModel.refresh(openRequestAccount)
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }
    LaunchedEffect(openRequest, currentRoute, isLoggedIn) {
        if (openRequest != null && isLoggedIn &&
            OpenRequestRules.showOver(currentRoute, authRoutes, CEREMONY_ROUTES, OPEN_REQUEST_ROUTE)
        ) {
            navController.navigate(OPEN_REQUEST_ROUTE) { launchSingleTop = true }
        }
    }

    // Any transition into logged-out clears a pending link, whatever the route.
    var wasLoggedIn by remember { mutableStateOf(isLoggedIn) }
    LaunchedEffect(isLoggedIn) {
        if (!isLoggedIn && wasLoggedIn) {
            pendingNavigation.clear()
            // What the signed-in phone scanned or was handed is not the next person's.
            PendingSetupLinks.clear()
            ScanHandoff.clear()
        }
        wasLoggedIn = isLoggedIn
    }

    // Open a channel from a deep link / notification tap, only while signed in.
    // The "home" entry must be on the stack first (not during login screens).
    LaunchedEffect(isLoggedIn, pendingChannelId, currentRoute, currentUserId) {
        val id = pendingChannelId
        val tag = pendingNavigation.userTag
        if (id != null && PendingNavigationRules.shouldDrop(isLoggedIn, tag, currentUserId)) {
            pendingNavigation.clear()
        } else if (id != null && PendingNavigationRules.shouldConsume(
                isLoggedIn, tag, currentUserId, currentRoute, authRoutes
            )
        ) {
            pendingNavigation.consume()
            navController.navigate("channel/$id") {
                popUpTo("home")
                launchSingleTop = true
            }
        }
    }

    // Voice overlay state: a call keeps running when the user leaves the voice
    // screen; the bar shows on every other screen and leads back to it.
    val voiceOverlayViewModel: VoiceOverlayViewModel = hiltViewModel()
    val voiceChannelId by voiceOverlayViewModel.currentChannelId.collectAsState()
    val voiceChannelName by voiceOverlayViewModel.channelName.collectAsState()
    val voiceIsMuted by voiceOverlayViewModel.isMuted.collectAsState()
    val voiceLinkState by voiceOverlayViewModel.linkState.collectAsState()
    val voiceEndNotice by voiceOverlayViewModel.endNotice.collectAsState()
    val voiceIsCall by voiceOverlayViewModel.isCall.collectAsState()
    val context = androidx.compose.ui.platform.LocalContext.current
    val showOverlay = shouldShowVoiceOverlay(voiceChannelId, currentRoute)

    // The bars below the screen keep clear of the navigation bar, so the screen above must not do it again.
    val barsBelow = voiceEndNotice != null || showOverlay
    val screenInsets = if (barsBelow) Modifier.consumeWindowInsets(WindowInsets.navigationBars) else Modifier

    Column(modifier = Modifier.fillMaxSize()) {
        Box(modifier = Modifier.weight(1f).then(screenInsets)) {
            NavHost(navController = navController, startDestination = startDestination) {
                composable("server_url") {
                    ServerUrlScreen(
                        onConnectSuccess = {
                            navController.navigate("login") {
                                popUpTo("server_url") { inclusive = true }
                            }
                        },
                        onScanQrCode = {
                            navController.navigate(SCAN_SETUP_ROUTE)
                        },
                        onBack = {
                            navController.navigate("login") {
                                popUpTo("server_url") { inclusive = true }
                            }
                        }
                    )
                }

                composable("login") {
                    // Never shown while the phone belongs elsewhere: the redirect above moves on.
                    if (signedOutRedirect(entry, "login") == null) LoginScreen(
                        onNavigateToRegister = {
                            navController.navigate("register")
                        },
                        onLoginSuccess = {
                            navController.navigate("home") {
                                popUpTo("login") { inclusive = true }
                            }
                        },
                        onChangeServer = {
                            // Replace login so no screen below keeps the old server's state.
                            navController.navigate("server_url") {
                                popUpTo("login") { inclusive = true }
                            }
                        },
                        onSetUpPhone = { navController.navigate(SCAN_SETUP_ROUTE) },
                    )
                }

                composable("register") {
                    RegisterScreen(
                        onNavigateToLogin = {
                            navController.popBackStack()
                        },
                        onRegistered = { entry -> PendingSetupLinks.post(entry) }
                    )
                }

                composable("home") {
                    HomeScreen(
                        onNavigateToTextChannel = { channelId ->
                            navController.navigate("channel/$channelId")
                        },
                        onNavigateToVoiceChannel = { channelId ->
                            navController.navigate("voice/$channelId")
                        },
                        onNavigateToSettings = {
                            navController.navigate("settings")
                        },
                        onNavigateToDms = {
                            navController.navigate("dms")
                        },
                        onNavigateToScan = { navController.navigate(SCAN_ROUTE) },
                    )
                }

                composable("dms") {
                    DmListScreen(
                        onOpenDm = { channelId ->
                            navController.navigate("channel/$channelId")
                        },
                        onNavigateBack = { navController.popBackStack() },
                        onScan = { navController.navigate(SCAN_ROUTE) },
                        onNewMessage = { navController.navigate(NEW_MESSAGE_ROUTE) { launchSingleTop = true } },
                    )
                }

                composable(NEW_MESSAGE_ROUTE) {
                    NewMessageScreen(
                        // Back from the conversation returns to the chat list, not to the picker.
                        onOpenDm = { channelId ->
                            navController.navigate("channel/$channelId") { popUpTo(NEW_MESSAGE_ROUTE) { inclusive = true } }
                        },
                        onNavigateBack = { navController.popBackStack() },
                    )
                }

                composable("channel/{channelId}") {
                    TextChannelScreen(
                        currentUserId = currentUserId ?: "",
                        onNavigateBack = { navController.popBackStack() }
                    )
                }

                composable(VOICE_ROUTE) {
                    VoiceChannelScreen(
                        onNavigateBack = { navController.popBackStack() }
                    )
                }

                composable("settings") {
                    val adminEntry: AdminEntryViewModel = hiltViewModel()
                    val isAdmin by adminEntry.isAdmin.collectAsState()
                    SettingsScreen(
                        onOpenAdmin = if (isAdmin) ({ navController.navigate(ADMIN_ROUTE) }) else null,
                        appVersion = appVersion,
                        onNavigateBack = { navController.popBackStack() },
                        onLogout = {
                            navController.navigate("login") {
                                popUpTo(0) { inclusive = true }
                            }
                        },
                        onOpenSecurity = { navController.navigate(SECURITY_SETTINGS_ROUTE) },
                    )
                }

                composable(CONFIRM_ROUTE) {
                    ConfirmItsYouScreen(
                        onSignedIn = {
                            navController.navigate("home") { popUpTo(0) { inclusive = true } }
                        },
                        onSignedOut = {
                            navController.navigate("login") { popUpTo(0) { inclusive = true } }
                        },
                        onWorking = { confirming = it },
                    )
                }

                composable(CONFIRM_RENEW_ROUTE) {
                    ConfirmItsYouScreen(
                        renewal = true,
                        onSignedIn = { navController.popBackStack() },
                        onLater = { navController.popBackStack() },
                        onSignedOut = {
                            navController.navigate("login") { popUpTo(0) { inclusive = true } }
                        },
                    )
                }

                composable(SCAN_ROUTE) {
                    ScanScreen(
                        mode = ScanMode.SIGN_IN_OR_SETUP,
                        onLogin = { payload ->
                            ScanHandoff.putLogin(payload)
                            navController.navigate(APPROVE_LOGIN_ROUTE) { popUpTo(SCAN_ROUTE) { inclusive = true } }
                        },
                        onSetup = { payload ->
                            PendingSetupLinks.post(SetupEntry(payload.origin, payload.tokenB64u, SetupEntry.Source.SCAN))
                            // The scanner (and its camera) does not stay underneath the setup.
                            navController.navigate(SETUP_FLOW_ROUTE) {
                                popUpTo(SCAN_ROUTE) { inclusive = true }
                                launchSingleTop = true
                            }
                        },
                        onBack = { navController.popBackStack() },
                    )
                }

                composable(APPROVE_LOGIN_ROUTE) {
                    LoginApprovalScreen(
                        takePayload = ScanHandoff::takeLogin,
                        onRescan = {
                            navController.navigate(SCAN_ROUTE) { popUpTo(APPROVE_LOGIN_ROUTE) { inclusive = true } }
                        },
                        onDone = { navController.popBackStack() },
                    )
                }

                composable(SECURITY_SETTINGS_ROUTE) {
                    SecuritySettingsScreen(
                        onBack = { navController.popBackStack() },
                        onAddPhone = { navController.navigate(ADD_PHONE_ROUTE) },
                        onSignedOut = { navController.navigate("login") { popUpTo(0) { inclusive = true } } },
                        onOpenSecurityLog = { navController.navigate(SECURITY_LOG_ROUTE) },
                    )
                }

                composable(SECURITY_LOG_ROUTE) {
                    SecurityLogScreen(onBack = { navController.popBackStack() })
                }

                composable(OPEN_REQUEST_ROUTE) {
                    OpenRequestPrompt(onDone = { navController.popBackStack() }, viewModel = openRequestViewModel)
                }

                composable(ADMIN_ROUTE) {
                    AdminUsersScreen(
                        onBack = { navController.popBackStack() },
                        onOpenUser = { id -> navController.navigate("admin/user/$id") },
                    )
                }

                composable("admin/user/{userId}") {
                    AdminUserScreen(
                        onBack = { navController.popBackStack() },
                        onSetUpPhone = { id -> navController.navigate("admin/user/$id/setup") },
                    )
                }

                composable("admin/user/{userId}/setup") {
                    AdminSetupPhoneScreen(onDone = { navController.popBackStack() })
                }

                composable(ADD_PHONE_ROUTE) {
                    AddPhoneScreen(mode = IssuerMode.Own, onDone = { navController.popBackStack() })
                }

                composable(SCAN_SETUP_ROUTE) {
                    SetupScanScreen(
                        onSignedIn = { navController.navigate("home") { popUpTo(0) { inclusive = true } } },
                        onBack = { navController.popBackStack() },
                        onWaiting = { navController.navigate(SETUP_PENDING_ROUTE) { popUpTo(SCAN_SETUP_ROUTE) { inclusive = true } } },
                    )
                }

                composable(SETUP_FLOW_ROUTE) {
                    // Memory only (never saved state): the setup code is a secret. The screen hands a
                    // pending link to the one setup exactly once and clears it then.
                    SetupFlowScreen(
                        link = pendingSetup,
                        onLinkTaken = PendingSetupLinks::consume,
                        onSignedIn = { navController.navigate("home") { popUpTo(0) { inclusive = true } } },
                        onBack = { if (!navController.popBackStack()) navController.navigate("login") },
                        // Restored without its (memory-only) setup code: scan it again.
                        onRescan = {
                            navController.navigate(SCAN_SETUP_ROUTE) { popUpTo(SETUP_FLOW_ROUTE) { inclusive = true } }
                        },
                    )
                }

                composable(SETUP_PENDING_ROUTE) {
                    SetupPendingScreen(
                        onSignedIn = { navController.navigate("home") { popUpTo(0) { inclusive = true } } },
                        onEnded = { navController.navigate("login") { popUpTo(0) { inclusive = true } } },
                    )
                }
            }
        }

        // Below the screen, above the system's navigation bar (the app draws edge to edge).
        if (barsBelow) Column(modifier = Modifier.navigationBarsPadding()) {
            // Why a call ended on its own (rejoin failed, removed): every screen, with Rejoin where it applies.
            voiceEndNotice?.let { notice ->
                VoiceEndNoticeBar(
                    notice = notice,
                    onRejoin = { voiceOverlayViewModel.onRejoin() },
                    onDismiss = { voiceOverlayViewModel.onDismissNotice() }
                )
            }

            // Voice overlay bar — visible on non-voice screens when in a voice channel
            if (showOverlay) {
                VoiceOverlay(
                    channelName = voiceChannelName,
                    isMuted = voiceIsMuted,
                    status = voiceLinkState.statusText(),
                    onMuteToggle = { voiceOverlayViewModel.onToggleMute() },
                    onTap = {
                        if (voiceIsCall) {
                            context.startActivity(io.wolftown.kaiku.ui.call.CallIntents.screen(context))
                        } else {
                            voiceChannelId?.let { channelId ->
                                navController.navigate("voice/$channelId") { launchSingleTop = true }
                            }
                        }
                    },
                    onDisconnect = { voiceOverlayViewModel.onDisconnect() }
                )
            }
        }
    }
}

/** "New message": pick a person to write to. */
const val NEW_MESSAGE_ROUTE = "dms/new"

/** The route that opens [entry]; null for [AppEntry.UNREADABLE], which has its own screen outside navigation. */
internal fun entryRoute(entry: AppEntry): String? = when (entry) {
    AppEntry.HOME -> "home"
    AppEntry.CONFIRM_ITS_YOU -> CONFIRM_ROUTE
    AppEntry.WAITING_SETUP -> SETUP_PENDING_ROUTE
    AppEntry.SIGN_IN -> "login"
    AppEntry.SERVER_ADDRESS -> "server_url"
    AppEntry.UNREADABLE -> null
}

/** The routes of a setup of this phone: the scanner for setup codes, the setup screen, the waiting screen. */
internal val SETUP_ROUTES = setOf(SCAN_SETUP_ROUTE, SETUP_FLOW_ROUTE, SETUP_PENDING_ROUTE)

/** The routes of a sign-in without this phone's key, and of choosing its server. */
internal val SIGN_IN_ROUTES = setOf("login", "register", "server_url")

/** Every route a signed-out phone may be on. */
internal val SIGNED_OUT_ROUTES = SIGN_IN_ROUTES + SETUP_ROUTES + CONFIRM_ROUTE

/** Whether [route] needs a signed-in [session] that is not there; false while the route is not known yet. */
internal fun needsSignIn(session: AuthSession, route: String?): Boolean =
    session !is AuthSession.LoggedIn && route != null && route !in SIGNED_OUT_ROUTES

/**
 * Where a signed-out phone on [route] has to go instead, by its [entry] ([io.wolftown.kaiku.data.keydevice.appEntry]);
 * null: it may stay. A stored setup that has not finished allows only its own routes; a lapsed key
 * device never shows a sign-in without its key.
 */
internal fun signedOutRedirect(entry: AppEntry, route: String?): String? = when {
    route == null -> null
    entry == AppEntry.WAITING_SETUP -> if (route in SETUP_ROUTES) null else SETUP_PENDING_ROUTE
    entry == AppEntry.CONFIRM_ITS_YOU -> if (route in SIGN_IN_ROUTES) CONFIRM_ROUTE else null
    else -> null
}

/** L2-A11: the lapsed key device's sign-in screen. */
const val CONFIRM_ROUTE = "confirm_its_you"

/** The B.4 renewal prompt over a running session. */
const val CONFIRM_RENEW_ROUTE = "confirm_its_you_renew"

/** The one scanner in the full app (sign-in and setup codes). */
const val SCAN_ROUTE = "scan"

/** The scanner for setup codes only (before sign-in). */
const val SCAN_SETUP_ROUTE = "scan_setup"

/** Confirming a PC sign-in after a scan (Task B8). */
const val APPROVE_LOGIN_ROUTE = "approve_login"

/** Setting up this phone from a setup code or link (L2-A1). */
const val SETUP_FLOW_ROUTE = "setup_flow"

/** A setup that waits for its ready time (L2-A13; E1's start destination for `Pending`). */
const val SETUP_PENDING_ROUTE = "setup_pending"

/** "Add a phone" on a key phone (F5a issuer). */
const val ADD_PHONE_ROUTE = "add_phone"

/** Security settings on the phone (Task B11). */
const val SECURITY_SETTINGS_ROUTE = "settings/security"

/** The read-only security log (a security notification opens it). */
const val SECURITY_LOG_ROUTE = "security_log"

/** The full-screen open-request prompt (L2-A10). */
const val OPEN_REQUEST_ROUTE = "open_request"

/** Running ceremonies the open-request prompt never interrupts (it follows once they end). */
val CEREMONY_ROUTES = setOf(
    SCAN_ROUTE, APPROVE_LOGIN_ROUTE, ADD_PHONE_ROUTE, CONFIRM_RENEW_ROUTE, "admin/user/{userId}/setup",
)

/** Whether a phone that is to be set up again has arrived where its setup starts: signed out, no key left, at the sign-in. */
internal fun opensSetupScanner(isLoggedIn: Boolean, entry: AppEntry, route: String?): Boolean =
    !isLoggedIn && entry == AppEntry.SIGN_IN && route == "login"

/**
 * Whether the request to open that scanner is settled another way: somebody is signed in (the
 * session itself, which is ahead of `isLoggedIn`), or a setup is open already.
 */
internal fun setupRequestOver(session: AuthSession, route: String?): Boolean =
    session is AuthSession.LoggedIn || route in SETUP_ROUTES

/**
 * Whether a waiting setup link may open its screen over [route]: not before the first route is
 * known, not over itself, never over a running ceremony, and not over an open account
 * request, where the person is in the middle of an answer (it follows once that ends). A signed-out
 * key phone rests on "Confirm it's you": there it waits only while a confirmation runs ([confirming]).
 */
internal fun setupLinkOpensOver(route: String?, confirming: Boolean): Boolean =
    route != null && route !in SETUP_LINK_WAITS && !(route == CONFIRM_ROUTE && confirming)

private val SETUP_LINK_WAITS = CEREMONY_ROUTES + SETUP_FLOW_ROUTE + OPEN_REQUEST_ROUTE

/** The small admin area on the admin's own key phone (F5c, coordinator call 1). */
const val ADMIN_ROUTE = "admin"
