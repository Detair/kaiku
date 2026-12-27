package io.wolftown.kaiku.ui.voice

import android.Manifest
import android.content.Context
import android.content.ContextWrapper
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.provider.Settings
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.background
import androidx.compose.foundation.border
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.grid.GridCells
import androidx.compose.foundation.lazy.grid.LazyVerticalGrid
import androidx.compose.foundation.lazy.grid.items
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material.icons.filled.Call
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.hilt.navigation.compose.hiltViewModel
import io.wolftown.kaiku.R
import io.wolftown.kaiku.data.voice.statusText
import io.wolftown.kaiku.data.voice.AudioRoute
import io.wolftown.kaiku.data.ws.ScreenShareInfo
import io.wolftown.kaiku.data.ws.VoiceParticipant
import org.webrtc.VideoTrack

/**
 * Full-screen voice channel view.
 *
 * Layout:
 * - Top bar with channel name and back button (leaves voice on back)
 * - Screen share area (placeholder, shown when active)
 * - Participant grid: 2-column LazyVerticalGrid
 * - Bottom bar: mute toggle, audio route picker, disconnect button
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun VoiceChannelScreen(
    onNavigateBack: () -> Unit,
    viewModel: VoiceViewModel = hiltViewModel()
) {
    val channelName by viewModel.channelName.collectAsState()
    val participants by viewModel.participants.collectAsState()
    val isMuted by viewModel.isMuted.collectAsState()
    val isConnected by viewModel.isConnected.collectAsState()
    val linkState by viewModel.linkState.collectAsState()
    val isInChannel by viewModel.isInChannel.collectAsState()
    val screenShares by viewModel.screenShares.collectAsState()
    val remoteVideoTracks by viewModel.remoteVideoTracks.collectAsState()
    val layerPreferences by viewModel.layerPreferences.collectAsState()
    val currentRoute by viewModel.currentRoute.collectAsState()
    val availableRoutes by viewModel.availableRoutes.collectAsState()
    val error by viewModel.error.collectAsState()

    val context = LocalContext.current
    val snackbarHostState = remember { SnackbarHostState() }

    // --- Runtime permissions (RECORD_AUDIO gates joining) ---------------------
    var askedBefore by rememberSaveable { mutableStateOf(false) }
    var pendingDecision by remember { mutableStateOf<VoicePermissionDecision?>(null) }
    var evaluate: () -> Unit = {}

    val permissionLauncher = rememberLauncherForActivityResult(
        ActivityResultContracts.RequestMultiplePermissions()
    ) { evaluate() }

    evaluate = {
        val micGranted = ContextCompat.checkSelfPermission(
            context, Manifest.permission.RECORD_AUDIO
        ) == PackageManager.PERMISSION_GRANTED
        val activity = context.findComponentActivity()
        val rationale = activity != null && ActivityCompat.shouldShowRequestPermissionRationale(
            activity, Manifest.permission.RECORD_AUDIO
        )
        when (val decision = VoicePermissions.decide(micGranted, rationale, askedBefore)) {
            VoicePermissionDecision.Join -> {
                pendingDecision = null
                viewModel.onJoin()
            }
            VoicePermissionDecision.Request -> {
                pendingDecision = null
                askedBefore = true
                permissionLauncher.launch(
                    VoicePermissions.toRequest(Build.VERSION.SDK_INT).toTypedArray()
                )
            }
            VoicePermissionDecision.ShowRationale,
            VoicePermissionDecision.OpenSettings -> pendingDecision = decision
        }
    }

    // Decide once on first composition. Re-entering an already joined channel is a
    // no-op in the ViewModel.
    LaunchedEffect(Unit) { evaluate() }

    error?.let { errorRes ->
        val message = stringResource(errorRes)
        LaunchedEffect(errorRes) {
            snackbarHostState.showSnackbar(message)
            viewModel.clearError()
        }
    }

    if (pendingDecision == VoicePermissionDecision.ShowRationale) {
        AlertDialog(
            onDismissRequest = { pendingDecision = null },
            text = { Text(stringResource(R.string.voice_permission_rationale)) },
            confirmButton = {
                TextButton(onClick = {
                    pendingDecision = null
                    askedBefore = true
                    permissionLauncher.launch(
                        VoicePermissions.toRequest(Build.VERSION.SDK_INT).toTypedArray()
                    )
                }) { Text(stringResource(R.string.voice_permission_continue)) }
            }
        )
    }

    var fullscreenStreamId by remember { mutableStateOf<String?>(null) }

    // Fullscreen mode: show only the screen share
    if (fullscreenStreamId != null) {
        val share = screenShares.find { it.streamId == fullscreenStreamId }
        if (share != null) {
            val videoTrack = findVideoTrackForStream(remoteVideoTracks, share.streamId)
            val currentLayer = layerPreferences[share.streamId] ?: "auto"
            // Back closes the full screen first, not the voice screen.
            BackHandler { fullscreenStreamId = null }
            ScreenShareView(
                fullscreen = true,
                videoTrack = videoTrack,
                screenShareInfo = share,
                eglContext = viewModel.eglContext,
                currentLayer = currentLayer,
                onLayerChange = { viewModel.onSetLayerPreference(share.streamId, it) },
                onToggleFullscreen = { fullscreenStreamId = null },
                modifier = Modifier.fillMaxSize()
            )
            return
        } else {
            // Screen share ended while in fullscreen — exit fullscreen
            fullscreenStreamId = null
        }
    }

    Scaffold(
        snackbarHost = { SnackbarHost(snackbarHostState) },
        topBar = {
            TopAppBar(
                title = { Text(stringResource(R.string.chat_title_channel, channelName)) },
                navigationIcon = {
                    IconButton(onClick = {
                        viewModel.onLeave()
                        onNavigateBack()
                    }) {
                        Icon(
                            imageVector = Icons.AutoMirrored.Filled.ArrowBack,
                            contentDescription = stringResource(R.string.voice_leave_and_go_back)
                        )
                    }
                }
            )
        },
        bottomBar = {
            VoiceBottomBar(
                isMuted = isMuted,
                currentRoute = currentRoute,
                availableRoutes = availableRoutes,
                onToggleMute = viewModel::onToggleMute,
                onSwitchRoute = viewModel::onSwitchAudioRoute,
                onDisconnect = {
                    viewModel.onLeave()
                    onNavigateBack()
                }
            )
        }
    ) { paddingValues ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(paddingValues)
        ) {
            // Screen share area
            if (screenShares.isNotEmpty()) {
                ScreenShareArea(
                    screenShares = screenShares,
                    remoteVideoTracks = remoteVideoTracks,
                    layerPreferences = layerPreferences,
                    eglContext = viewModel.eglContext,
                    onLayerChange = viewModel::onSetLayerPreference,
                    onToggleFullscreen = { streamId -> fullscreenStreamId = streamId }
                )
            }

            // Connection status
            if (isInChannel && !isConnected) {
                LinearProgressIndicator(
                    modifier = Modifier.fillMaxWidth()
                )
            }
            val linkStatus = linkState.statusText()
            if (isInChannel && linkStatus != null) {
                Text(
                    text = stringResource(linkStatus),
                    style = MaterialTheme.typography.labelLarge,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(vertical = 4.dp)
                        // Spoken when it appears: the call dropping is otherwise silent for TalkBack.
                        .semantics { liveRegion = LiveRegionMode.Polite },
                    textAlign = TextAlign.Center
                )
            }

            // Not joined and not blocked on settings: let the user (re)start the join,
            // e.g. after dismissing the rationale dialog.
            if (!isInChannel && pendingDecision != VoicePermissionDecision.OpenSettings) {
                Box(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(16.dp),
                    contentAlignment = Alignment.Center
                ) {
                    Button(onClick = { evaluate() }) {
                        Text(stringResource(R.string.voice_join))
                    }
                }
            }

            // Microphone permanently denied: only the system settings can fix it.
            if (pendingDecision == VoicePermissionDecision.OpenSettings) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(16.dp),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    Text(
                        text = stringResource(R.string.voice_permission_needed),
                        style = MaterialTheme.typography.bodyLarge,
                        textAlign = TextAlign.Center
                    )
                    Button(onClick = {
                        context.startActivity(
                            Intent(
                                Settings.ACTION_APPLICATION_DETAILS_SETTINGS,
                                Uri.fromParts("package", context.packageName, null)
                            ).addFlags(Intent.FLAG_ACTIVITY_NEW_TASK)
                        )
                    }) { Text(stringResource(R.string.voice_permission_open_settings)) }
                    TextButton(onClick = { evaluate() }) {
                        Text(stringResource(R.string.common_try_again))
                    }
                }
            }

            // Participant grid
            if (participants.isEmpty()) {
                Box(
                    modifier = Modifier
                        .fillMaxSize()
                        .weight(1f),
                    contentAlignment = Alignment.Center
                ) {
                    Text(
                        text = stringResource(R.string.voice_no_one_here),
                        style = MaterialTheme.typography.bodyLarge,
                        color = MaterialTheme.colorScheme.onSurfaceVariant
                    )
                }
            } else {
                LazyVerticalGrid(
                    columns = GridCells.Fixed(2),
                    modifier = Modifier
                        .fillMaxSize()
                        .weight(1f),
                    contentPadding = PaddingValues(16.dp),
                    horizontalArrangement = Arrangement.spacedBy(12.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp)
                ) {
                    items(participants, key = { it.userId }) { participant ->
                        ParticipantCard(participant = participant)
                    }
                }
            }
        }
    }
}

@Composable
private fun ParticipantCard(participant: VoiceParticipant) {
    val isSpeaking = !participant.muted
    val borderColor = if (isSpeaking) {
        MaterialTheme.colorScheme.primary
    } else {
        Color.Transparent
    }

    Card(
        modifier = Modifier
            .fillMaxWidth()
            .aspectRatio(1f),
        colors = CardDefaults.cardColors(
            containerColor = MaterialTheme.colorScheme.surfaceVariant
        )
    ) {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(12.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.Center
        ) {
            // Avatar circle
            Box(
                modifier = Modifier
                    .size(64.dp)
                    .clip(CircleShape)
                    .background(MaterialTheme.colorScheme.primary.copy(alpha = 0.2f))
                    .border(
                        width = if (isSpeaking) 3.dp else 0.dp,
                        color = borderColor,
                        shape = CircleShape
                    ),
                contentAlignment = Alignment.Center
            ) {
                Text(
                    text = (participant.displayName ?: participant.username ?: "?")
                        .take(1)
                        .uppercase(),
                    style = MaterialTheme.typography.headlineMedium,
                    color = MaterialTheme.colorScheme.primary
                )
            }

            Spacer(modifier = Modifier.height(8.dp))

            // Display name
            Text(
                text = participant.displayName ?: participant.username ?: stringResource(R.string.voice_unknown_user),
                style = MaterialTheme.typography.bodyMedium,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
                textAlign = TextAlign.Center
            )

            // Mute indicator
            if (participant.muted) {
                Spacer(modifier = Modifier.height(4.dp))
                Text(
                    text = stringResource(R.string.voice_participants_muted),
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant
                )
            }
        }
    }
}

/**
 * Screen share area with support for multiple concurrent screen shares.
 *
 * Single share: renders directly. Multiple shares: uses [HorizontalPager]
 * with page indicators. Takes ~60% of screen height when active.
 */
@Composable
private fun ScreenShareArea(
    screenShares: List<ScreenShareInfo>,
    remoteVideoTracks: Map<String, VideoTrack>,
    layerPreferences: Map<String, String>,
    eglContext: org.webrtc.EglBase.Context,
    onLayerChange: (String, String) -> Unit,
    onToggleFullscreen: (String) -> Unit
) {
    if (screenShares.size == 1) {
        // Single screen share — render directly
        val share = screenShares.first()
        val videoTrack = findVideoTrackForStream(remoteVideoTracks, share.streamId)
        val currentLayer = layerPreferences[share.streamId] ?: "auto"

        ScreenShareView(
            videoTrack = videoTrack,
            screenShareInfo = share,
            eglContext = eglContext,
            currentLayer = currentLayer,
            onLayerChange = { layer -> onLayerChange(share.streamId, layer) },
            onToggleFullscreen = { onToggleFullscreen(share.streamId) },
            modifier = Modifier
                .fillMaxWidth()
                .fillMaxHeight(0.6f)
                .padding(horizontal = 8.dp, vertical = 4.dp)
        )
    } else {
        // Multiple screen shares — horizontal pager
        val pagerState = rememberPagerState(pageCount = { screenShares.size })

        Column(
            modifier = Modifier
                .fillMaxWidth()
                .fillMaxHeight(0.6f)
        ) {
            HorizontalPager(
                state = pagerState,
                modifier = Modifier
                    .fillMaxWidth()
                    .weight(1f)
                    .padding(horizontal = 8.dp, vertical = 4.dp)
            ) { page ->
                val share = screenShares[page]
                val videoTrack = findVideoTrackForStream(remoteVideoTracks, share.streamId)
                val currentLayer = layerPreferences[share.streamId] ?: "auto"

                ScreenShareView(
                    videoTrack = videoTrack,
                    screenShareInfo = share,
                    eglContext = eglContext,
                    currentLayer = currentLayer,
                    onLayerChange = { layer -> onLayerChange(share.streamId, layer) },
                    onToggleFullscreen = { onToggleFullscreen(share.streamId) },
                    modifier = Modifier.fillMaxSize()
                )
            }

            // Page indicators
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(vertical = 4.dp),
                horizontalArrangement = Arrangement.Center
            ) {
                repeat(screenShares.size) { index ->
                    val color = if (pagerState.currentPage == index) {
                        MaterialTheme.colorScheme.primary
                    } else {
                        MaterialTheme.colorScheme.onSurfaceVariant.copy(alpha = 0.3f)
                    }
                    Box(
                        modifier = Modifier
                            .padding(horizontal = 3.dp)
                            .size(6.dp)
                            .clip(CircleShape)
                            .background(color)
                    )
                }
            }
        }
    }
}

/**
 * Finds the remote video track for a given screen share stream ID.
 *
 * The server labels video tracks with the stream ID in the track ID or mid.
 * Returns null if no matching track is found — no fallback to avoid
 * mismatching tracks when multiple screen shares are active.
 */
private fun findVideoTrackForStream(
    remoteVideoTracks: Map<String, VideoTrack>,
    streamId: String
): VideoTrack? {
    // Direct match by track ID containing the stream ID
    return remoteVideoTracks.entries.find { (trackId, _) ->
        trackId.contains(streamId)
    }?.value
}

@Composable
private fun VoiceBottomBar(
    isMuted: Boolean,
    currentRoute: AudioRoute,
    availableRoutes: Set<AudioRoute>,
    onToggleMute: () -> Unit,
    onSwitchRoute: (AudioRoute) -> Unit,
    onDisconnect: () -> Unit
) {
    var showRouteMenu by remember { mutableStateOf(false) }

    Surface(
        tonalElevation = 3.dp,
        modifier = Modifier.fillMaxWidth()
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                // The app draws edge to edge: without it the system's buttons cover these.
                .navigationBarsPadding()
                .padding(horizontal = 24.dp, vertical = 12.dp),
            horizontalArrangement = Arrangement.SpaceEvenly,
            verticalAlignment = Alignment.CenterVertically
        ) {
            // Mute/unmute toggle
            val muteDescription = stringResource(R.string.voice_microphone)
            val muteState = stringResource(if (isMuted) R.string.voice_participants_muted else R.string.voice_microphone_on)
            FilledIconToggleButton(
                checked = isMuted,
                onCheckedChange = { onToggleMute() },
                modifier = Modifier.semantics {
                    contentDescription = muteDescription
                    stateDescription = muteState
                }
            ) {
                if (isMuted) {
                    Text("🔇", style = MaterialTheme.typography.titleLarge)
                } else {
                    Text("🎤", style = MaterialTheme.typography.titleLarge)
                }
            }

            // Audio route picker
            Box {
                val routeDescription = stringResource(R.string.voice_audio_output)
                IconButton(
                    onClick = { showRouteMenu = true },
                    modifier = Modifier.semantics { contentDescription = routeDescription }
                ) {
                    Text(
                        text = when (currentRoute) {
                            AudioRoute.Speaker -> "🔊"
                            AudioRoute.Earpiece -> "📱"
                            AudioRoute.Bluetooth -> "🎧"
                            AudioRoute.WiredHeadset -> "🎧"
                        },
                        style = MaterialTheme.typography.titleLarge
                    )
                }

                DropdownMenu(
                    expanded = showRouteMenu,
                    onDismissRequest = { showRouteMenu = false }
                ) {
                    availableRoutes.forEach { route ->
                        DropdownMenuItem(
                            text = {
                                Row(verticalAlignment = Alignment.CenterVertically) {
                                    Text(
                                        text = stringResource(
                                            when (route) {
                                                AudioRoute.Speaker -> R.string.voice_route_speaker
                                                AudioRoute.Earpiece -> R.string.voice_route_earpiece
                                                AudioRoute.Bluetooth -> R.string.voice_route_bluetooth
                                                AudioRoute.WiredHeadset -> R.string.voice_route_wired_headset
                                            }
                                        )
                                    )
                                    if (route == currentRoute) {
                                        Spacer(modifier = Modifier.width(8.dp))
                                        Text(
                                            text = "✓",
                                            color = MaterialTheme.colorScheme.primary
                                        )
                                    }
                                }
                            },
                            onClick = {
                                onSwitchRoute(route)
                                showRouteMenu = false
                            }
                        )
                    }
                }
            }

            // Disconnect button
            FilledIconButton(
                onClick = onDisconnect,
                colors = IconButtonDefaults.filledIconButtonColors(
                    containerColor = MaterialTheme.colorScheme.error,
                    contentColor = MaterialTheme.colorScheme.onError
                )
            ) {
                Icon(
                    imageVector = Icons.Default.Call,
                    contentDescription = stringResource(R.string.voice_panel_disconnect)
                )
            }
        }
    }
}

private tailrec fun Context.findComponentActivity(): ComponentActivity? = when (this) {
    is ComponentActivity -> this
    is ContextWrapper -> baseContext.findComponentActivity()
    else -> null
}
