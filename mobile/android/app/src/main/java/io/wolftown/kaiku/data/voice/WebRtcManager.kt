package io.wolftown.kaiku.data.voice

import io.wolftown.kaiku.data.api.IceServer
import io.wolftown.kaiku.data.api.VoiceApi
import io.wolftown.kaiku.di.VoiceCoroutineScope
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import org.webrtc.AudioSource
import org.webrtc.AudioTrack
import org.webrtc.DataChannel
import org.webrtc.EglBase
import org.webrtc.IceCandidate
import org.webrtc.MediaConstraints
import org.webrtc.MediaStream
import org.webrtc.MediaStreamTrack
import org.webrtc.PeerConnection
import org.webrtc.PeerConnectionFactory
import org.webrtc.RtpTransceiver
import org.webrtc.SdpObserver
import org.webrtc.SessionDescription
import org.webrtc.VideoTrack
import java.util.logging.Level
import java.util.logging.Logger
import javax.inject.Inject
import javax.inject.Singleton

/**
 * Manages the WebRTC PeerConnection for voice chat.
 *
 * Uses `stream-webrtc-android` (package: `io.getstream.webrtc.android`)
 * which re-exports Google WebRTC classes under the `org.webrtc` package.
 *
 * Signaling flow (subscriber, server-initiated):
 * 1. Server sends SDP offer via WebSocket (`VoiceSubscriberOffer`)
 * 2. [handleSubscriberOffer] sets the remote description and creates an SDP answer
 * 3. The answer is delivered via [onSubscriberAnswer] callback
 * 4. ICE candidates are exchanged bidirectionally
 *
 * Signaling flow (publisher, Android-initiated):
 * 1. [createPublisherOffer] builds the publisher PC + mic track and creates an offer
 * 2. The offer is delivered via [onPublisherOffer] callback (sent to server)
 * 3. Server returns an SDP answer; [handlePublisherAnswer] applies it
 * 4. ICE candidates are exchanged bidirectionally with `pc_type = "publisher"`
 *
 * Testable logic (ICE serialization, mute state) is kept in pure
 * data classes ([IceCandidateData]) and simple boolean fields so that
 * JVM unit tests can validate them without the Android WebRTC runtime.
 *
 * **Locks and WebRTC's threads.** Most calls into WebRTC (`setEnabled`,
 * `close`, `dispose`, `createPeerConnection`, `createOffer`/`createAnswer`,
 * `setLocalDescription`/`setRemoteDescription`, `addIceCandidate`,
 * `addTransceiver`, `getStats`) wait for WebRTC's signalling thread, and
 * WebRTC's callbacks (the observers below) run on that thread. A thread that
 * calls into WebRTC while it holds a lock a callback may want therefore
 * blocks for good. The rule:
 * - Never call into WebRTC while holding [pcLock], the voice session lock
 *   (`VoiceRepository.sessionLock`), the socket lock (`KaikuWebSocket`) or the
 *   signalling state lock (`VoiceSignalling`). Those four are the locks
 *   callbacks may take, each only for a short section that calls nothing
 *   blocking.
 * - [micLock] and [disposeLock] may be held across calls into WebRTC. No
 *   callback takes them, nor the teardown mutex of the repository.
 * - Callbacks may call back into WebRTC (they are on its thread), holding
 *   none of these locks.
 */
@Singleton
class WebRtcManager @Inject constructor(
    private val voiceApi: VoiceApi,
    private val eglBaseProvider: EglBaseProvider,
    private val factoryProvider: PeerConnectionFactoryProvider,
    @VoiceCoroutineScope private val voiceScope: CoroutineScope,
) {
    companion object {
        private val logger = Logger.getLogger("WebRtcManager")
        private const val LOCAL_AUDIO_TRACK_ID = "kaiku-local-audio"
        private const val MAX_PENDING_CANDIDATES = 100
    }

    // -- State ----------------------------------------------------------------

    private val initMutex = Mutex()
    private var factory: PeerConnectionFactory? = null
    /** Marked @Volatile so concurrent observers (WS event collector, WebRTC native callbacks)
     *  reliably see the null assignment in [closePeerConnections]. The check-then-use race
     *  in [addIceCandidate] / [handleSubscriberOffer] is tolerated by the surrounding try/catch. */
    @Volatile
    private var subscriberPc: PeerConnection? = null
    private var audioSource: AudioSource? = null
    private var subscriberRemoteDescriptionSet = false
    private val subscriberPendingCandidates = mutableListOf<String>()  // buffered JSON strings

    // Publisher PC — uploads local mic to SFU
    @Volatile private var publisherPc: PeerConnection? = null
    // NOTE: publisherRemoteDescriptionSet and publisherPendingCandidates are
    // mutated from both the WebRTC signaling thread (via Observer callbacks) and
    // the IO dispatcher (via addIceCandidate from WS events). Phase 2 audit will
    // add @Volatile + synchronization for both PCs consistently.
    private var publisherRemoteDescriptionSet = false
    private val publisherPendingCandidates = mutableListOf<String>()

    /** Test-only accessor for the buffered subscriber ICE candidate count. */
    internal fun subscriberPendingCandidatesSize(): Int = subscriberPendingCandidates.size

    /** Test-only accessor for the buffered publisher ICE candidate count. */
    internal fun publisherPendingCandidatesSize(): Int = publisherPendingCandidates.size

    /** Test-only mutator for publisher ICE state (drives [publisherLink] in unit tests). */
    internal fun setPublisherIceStateForTest(state: PeerConnection.IceConnectionState?) {
        synchronized(pcLock) { _publisherLink.value = PublisherLink(generation, state.isConnected()) }
    }

    /** Test-only: whether a subscriber / publisher connection is installed. */
    internal fun hasSubscriberPcForTest(): Boolean = subscriberPc != null
    internal fun hasPublisherPcForTest(): Boolean = publisherPc != null

    /**
     * Test-only: runs inside the publisher's ICE callback right after its
     * identity check, while the callback holds the connection monitor (to
     * interleave a concurrent [closePeerConnections] in tests).
     */
    @Volatile
    internal var afterIdentityCheckForTest: (() -> Unit)? = null

    /**
     * Lazy so tests that never touch video rendering never trigger EGL init,
     * and so production startup defers the native cost until first use.
     *
     * Exposed via the `eglBase` accessor below. The same process-wide instance the
     * video decoder of the factory uses ([EglBaseProvider]); dispose() does not release it.
     */
    private val _eglBase: Lazy<EglBase> = lazy { eglBaseProvider.get() }

    /** Shared EGL context for video rendering (SurfaceViewRenderer). */
    val eglBase: EglBase get() = _eglBase.value

    /**
     * The local microphone audio track of the current connections, null
     * until [createPublisherOffer] made it and after [closePeerConnections]
     * disposed it. Written under [micLock].
     */
    @Volatile
    var localAudioTrack: AudioTrack? = null
        private set

    /**
     * Serialises everything that touches the microphone track: its creation
     * ([createPublisherOffer]), [setMuted] and its disposal
     * ([closePeerConnections]). So a mute never reaches a track that is being
     * disposed, and a track is never created from a mute state that is just
     * changing. Unlike [pcLock] it is held across the calls into WebRTC; that
     * is safe because no WebRTC callback takes it (see the class comment).
     */
    private val micLock = Any()

    private val _remoteAudioTracks = MutableStateFlow<Map<String, AudioTrack>>(emptyMap())
    /** Remote audio tracks keyed by track ID. */
    val remoteAudioTracks: StateFlow<Map<String, AudioTrack>> = _remoteAudioTracks.asStateFlow()

    private val _remoteVideoTracks = MutableStateFlow<Map<String, VideoTrack>>(emptyMap())
    /** Remote video tracks (screen shares) keyed by track ID. */
    val remoteVideoTracks: StateFlow<Map<String, VideoTrack>> = _remoteVideoTracks.asStateFlow()

    /** Whether the microphone is muted: the state every microphone track is created from. */
    @Volatile
    var isMuted: Boolean = false
        private set

    /**
     * Guards [generation], the installed connections and [publisherLink].
     * Retiring connections ([closePeerConnections]) and every publisher ICE
     * state update (identity check + state change) happen under it, so a
     * callback of a retired connection can never publish its state after the
     * retirement. Never held while calling into WebRTC or into callers (see
     * the class comment).
     */
    private val pcLock = Any()

    private val _publisherLink = MutableStateFlow(PublisherLink(generation = 0L, connected = false))

    /**
     * Whether the publisher PC (the mic upload) is ICE-connected, together with
     * the generation of that connection: the call is up (C32 amendment). The
     * subscriber PC is not required: in a channel where nobody else publishes,
     * the server never offers it. A success only counts for the connection
     * whose generation it carries. Reset by [closePeerConnections].
     */
    val publisherLink: StateFlow<PublisherLink> = _publisherLink.asStateFlow()

    /**
     * Bumped by [closePeerConnections]. Every observer remembers the value it
     * was created with and drops its callbacks once it differs, so a late ICE,
     * track or SDP callback from a closed connection never reaches the current
     * call (identity check). Written under [pcLock].
     */
    @Volatile
    private var generation = 0L

    /** The generation of the connections that are (or will be) installed now. */
    val currentGeneration: Long get() = generation

    /**
     * The publisher's ICE state read from the connection itself (proof of
     * carried), not from the last callback. Waits for WebRTC's thread:
     * call it holding none of the locks a callback takes.
     */
    fun publisherConnectedNow(): Boolean = synchronized(disposeLock) {
        // Under [disposeLock]: a connection retired meanwhile is not disposed while it is read.
        val pc = publisherPc ?: return false
        try {
            pc.iceConnectionState().isConnected()
        } catch (e: IllegalStateException) {
            false
        }
    }

    /**
     * Held across closing and disposing the connections, across
     * [publisherConnectedNow] and across applying what the server sent
     * ([handleSubscriberOffer], [handlePublisherAnswer], [addIceCandidate]),
     * so a connection is never read or called while it is disposed. No
     * callback takes it; it may be held across calls into WebRTC.
     */
    private val disposeLock = Any()

    // -- Callbacks ------------------------------------------------------------

    /** Called when an SDP answer has been created and is ready to send. */
    @Volatile var onSubscriberAnswer: ((String) -> Unit)? = null

    /** Called when a new local ICE candidate is available (JSON string). */
    @Volatile var onSubscriberIceCandidate: ((String) -> Unit)? = null

    /** Called when the publisher SDP offer is ready to send to the server. */
    @Volatile var onPublisherOffer: ((String) -> Unit)? = null

    /** Called when a new publisher ICE candidate is available (JSON string). */
    @Volatile var onPublisherIceCandidate: ((String) -> Unit)? = null

    /** Called when a remote track is received. */
    @Volatile var onTrackAdded: ((MediaStreamTrack) -> Unit)? = null

    /** Called when an SDP or ICE error occurs that prevents voice connection. */
    @Volatile var onError: ((String) -> Unit)? = null

    /**
     * Called with the generation of the reporting connection when the
     * publisher reports ICE `DISCONNECTED` (may recover by itself) or is
     * connected again ([IceTrouble.Recovered]), and when either connection
     * reports `FAILED` (will not recover). The caller decides what to do;
     * nothing is torn down here. Runs on WebRTC's signalling thread.
     */
    @Volatile var onIceTrouble: ((IceTrouble, Long) -> Unit)? = null

    // -- Lifecycle ------------------------------------------------------------

    /**
     * Takes the process-wide [PeerConnectionFactory] from [factoryProvider].
     *
     * Must be called before [createSubscriberPeerConnection] or
     * [createPublisherOffer]. Safe to call multiple times (every join does);
     * the factory is created once per process and never disposed here.
     */
    suspend fun initialize(): Unit = initMutex.withLock {
        if (factory != null) return
        factory = factoryProvider.get()
    }

    /**
     * Creates the subscriber [PeerConnection], fetching ICE server configuration
     * from the server API.
     *
     * The subscriber PC is receive-only — remote audio and video tracks
     * (other users' mics + screen shares) are surfaced via [remoteAudioTracks]
     * and [remoteVideoTracks]. The mic upload is handled by the publisher PC
     * (see [createPublisherOffer]), so no local track is added here.
     *
     * Call [initialize] first.
     *
     * The new connection is installed through [guard] in one step with the
     * caller's liveness check (under the caller's session monitor). If the
     * session ended meanwhile, the new connection is closed at once and false
     * is returned (nothing is installed).
     */
    suspend fun createSubscriberPeerConnection(guard: SessionGuard = SessionGuard.Always): Boolean {
        val pcFactory = factory ?: throw IllegalStateException(
            "PeerConnectionFactory not initialized. Call initialize() first."
        )

        // Fetch ICE servers from the Kaiku server
        val iceConfig = try {
            voiceApi.getIceServers()
        } catch (e: kotlin.coroutines.cancellation.CancellationException) {
            throw e
        } catch (e: Exception) {
            logger.log(Level.WARNING, "Failed to fetch ICE servers", e)
            onError?.invoke("Failed to fetch ICE servers: ${e.message}")
            throw e
        }

        val rtcIceServers = iceConfig.iceServers.map { server ->
            server.toRtcIceServer()
        }

        val rtcConfig = PeerConnection.RTCConfiguration(rtcIceServers).apply {
            sdpSemantics = PeerConnection.SdpSemantics.UNIFIED_PLAN
            continualGatheringPolicy =
                PeerConnection.ContinualGatheringPolicy.GATHER_CONTINUALLY
        }

        if (!guard.runIfCurrent {}) return false
        val pc = pcFactory.createPeerConnection(rtcConfig, createSubscriberObserver(generation))
            ?: throw IllegalStateException("Failed to create subscriber PeerConnection")
        if (!guard.runIfCurrent { synchronized(pcLock) { subscriberPc = pc } }) {
            discard(pc)
            return false
        }

        logger.info("Subscriber PeerConnection created with ${rtcIceServers.size} ICE servers")
        return true
    }

    /**
     * Creates the publisher [PeerConnection], adds the local mic track, and
     * creates an SDP offer. When the offer is ready, [onPublisherOffer] is
     * invoked with the SDP string.
     *
     * Android-initiated (the subscriber flow is server-initiated). Call
     * [initialize] first; safe to call after [closePeerConnections].
     *
     * The local mic ([audioSource] + [localAudioTrack]) is created here —
     * this is the single creation site post dual-PC refactor.
     *
     * [guard] works as in [createSubscriberPeerConnection]; returns whether
     * the publisher was installed.
     */
    suspend fun createPublisherOffer(guard: SessionGuard = SessionGuard.Always): Boolean {
        val pcFactory = factory ?: throw IllegalStateException(
            "PeerConnectionFactory not initialized. Call initialize() first."
        )

        publisherRemoteDescriptionSet = false
        publisherPendingCandidates.clear()

        val iceConfig = try {
            voiceApi.getIceServers()
        } catch (e: kotlin.coroutines.cancellation.CancellationException) {
            throw e
        } catch (e: Exception) {
            logger.log(Level.WARNING, "Failed to fetch ICE servers", e)
            onError?.invoke("Failed to fetch ICE servers: ${e.message}")
            throw e
        }

        val rtcIceServers = iceConfig.iceServers.map { server -> server.toRtcIceServer() }
        val rtcConfig = PeerConnection.RTCConfiguration(rtcIceServers).apply {
            sdpSemantics = PeerConnection.SdpSemantics.UNIFIED_PLAN
            continualGatheringPolicy =
                PeerConnection.ContinualGatheringPolicy.GATHER_CONTINUALLY
        }

        if (!guard.runIfCurrent {}) return false
        val gen = generation
        val pub = pcFactory.createPeerConnection(rtcConfig, createPublisherObserver(gen))
            ?: throw IllegalStateException("Failed to create publisher PeerConnection")
        if (!guard.runIfCurrent { synchronized(pcLock) { publisherPc = pub } }) {
            discard(pub)
            return false
        }

        // Create and attach the local mic track — single site of creation.
        // One step with [setMuted]: a mute either comes before (the track is
        // created from it) or after (it finds the track).
        val track = synchronized(micLock) {
            val source = pcFactory.createAudioSource(MediaConstraints())
            audioSource = source
            pcFactory.createAudioTrack(LOCAL_AUDIO_TRACK_ID, source).also {
                it.setEnabled(!isMuted)
                localAudioTrack = it
            }
        }

        pub.addTransceiver(
            track,
            RtpTransceiver.RtpTransceiverInit(
                RtpTransceiver.RtpTransceiverDirection.SEND_ONLY
            )
        )

        pub.createOffer(
            object : SdpObserverAdapter("createPublisherOffer", errorSink(gen)) {
                override fun onCreateSuccess(desc: SessionDescription) {
                    // The publisher was replaced or closed meanwhile: nothing is set on it.
                    if (gen != generation) return
                    pub.setLocalDescription(
                        object : SdpObserverAdapter("setPublisherLocalDesc", errorSink(gen)) {
                            override fun onSetSuccess() {
                                super.onSetSuccess()
                                if (gen != generation) return
                                onPublisherOffer?.invoke(desc.description)
                                logger.info("Publisher SDP offer created and set")
                            }
                        },
                        desc
                    )
                }
            },
            MediaConstraints()
        )

        logger.info("Publisher PeerConnection created with ${rtcIceServers.size} ICE servers")
        return true
    }

    /** Closes a connection that was created for a session that ended meanwhile. */
    private fun discard(pc: PeerConnection) {
        pc.close()
        pc.dispose()
        logger.info("Discarded a PeerConnection created after the voice session ended")
    }

    /** [onError], but silent once the connections of generation [gen] are closed. */
    private fun errorSink(gen: Long): (String) -> Unit = { message ->
        if (gen == generation) onError?.invoke(message)
    }

    /**
     * Closes both the publisher and subscriber peer connections and releases
     * audio resources.
     *
     * Resets buffered ICE candidates, remote-description flags, and ICE state
     * flows so that a subsequent [createPublisherOffer] /
     * [createSubscriberPeerConnection] starts from a clean slate.
     */
    fun closePeerConnections(): Long {
        // Retire under the monitor: from here on no callback of these
        // connections passes its identity check or changes any state.
        val retired = synchronized(pcLock) {
            val newGeneration = ++generation
            val gone = Retired(newGeneration, publisherPc, subscriberPc)
            publisherPc = null
            subscriberPc = null
            publisherRemoteDescriptionSet = false
            subscriberRemoteDescriptionSet = false
            publisherPendingCandidates.clear()
            subscriberPendingCandidates.clear()
            // Clear remote-track flows first so observers don't reach into a disposed PC
            _remoteAudioTracks.value = emptyMap()
            _remoteVideoTracks.value = emptyMap()
            _publisherLink.value = PublisherLink(newGeneration, connected = false)
            gone
        }

        // Outside [pcLock]: dispose() and close() wait for WebRTC's thread and
        // may call back into the observers.
        // The microphone first, in one step with [setMuted]: from here on a
        // mute finds no track, and one that is being applied finishes first.
        synchronized(micLock) {
            val track = localAudioTrack
            val source = audioSource
            localAudioTrack = null
            audioSource = null
            track?.dispose()
            source?.dispose()
        }
        synchronized(disposeLock) {
            retired.publisher?.close()
            retired.publisher?.dispose()
            retired.subscriber?.close()
            retired.subscriber?.dispose()
        }

        logger.info("Publisher and subscriber PeerConnections closed")
        return retired.generation
    }

    private class Retired(
        val generation: Long,
        val publisher: PeerConnection?,
        val subscriber: PeerConnection?,
    )

    /**
     * Releases the peer connections, tracks and sources of the current call.
     * The factory, its audio device module and the shared EGL context stay
     * alive for the next join (one per process, see
     * [PeerConnectionFactoryProvider]).
     */
    fun dispose() {
        closePeerConnections()
        logger.info("WebRtcManager disposed")
    }

    // -- Signaling ------------------------------------------------------------

    /**
     * Handles an SDP offer from the server for the subscriber PC, if given only for the
     * connections of [forGeneration] (those a session installed; see [currentGeneration]).
     *
     * Sets the remote description to the offer, then creates and sets a local
     * SDP answer. When the answer is ready, [onSubscriberAnswer] is invoked.
     */
    fun handleSubscriberOffer(sdp: String, forGeneration: Long? = null): Unit = synchronized(disposeLock) {
        // Under [disposeLock]: a teardown disposes the connection after this call, not during it.
        // A signal meant for connections that were replaced since is not applied to new ones.
        if (forGeneration != null && forGeneration != generation) return
        val pc = subscriberPc ?: run {
            logger.warning("handleSubscriberOffer called but subscriber PC is null")
            onError?.invoke("Voice connection error: not initialized")
            return
        }

        subscriberRemoteDescriptionSet = false
        val offer = SessionDescription(SessionDescription.Type.OFFER, sdp)
        val gen = generation

        pc.setRemoteDescription(object : SdpObserverAdapter("setSubscriberRemoteDesc", errorSink(gen)) {
            override fun onSetSuccess() {
                if (gen != generation) return
                logger.info("Subscriber remote description set successfully")
                subscriberRemoteDescriptionSet = true
                drainSubscriberCandidates()
                pc.createAnswer(object : SdpObserverAdapter("createSubscriberAnswer", errorSink(gen)) {
                    override fun onCreateSuccess(desc: SessionDescription) {
                        // The subscriber was replaced or closed meanwhile: nothing is set on it.
                        if (gen != generation) return
                        pc.setLocalDescription(object : SdpObserverAdapter("setSubscriberLocalDesc", errorSink(gen)) {
                            override fun onSetSuccess() {
                                super.onSetSuccess()
                                if (gen != generation) return
                                onSubscriberAnswer?.invoke(desc.description)
                                logger.info("Subscriber SDP answer created and set")
                            }
                        }, desc)
                    }
                }, MediaConstraints())
            }
        }, offer)
    }

    /**
     * Handles an SDP answer from the server for the publisher PC.
     *
     * Sets the remote description to the answer, then drains any ICE
     * candidates buffered while the answer was outstanding.
     */
    fun handlePublisherAnswer(sdp: String, forGeneration: Long? = null): Unit = synchronized(disposeLock) {
        // Under [disposeLock]: a teardown disposes the connection after this call, not during it.
        // A signal meant for connections that were replaced since is not applied to new ones.
        if (forGeneration != null && forGeneration != generation) return
        val pc = publisherPc ?: run {
            logger.warning("handlePublisherAnswer called but publisher PC is null")
            return
        }
        val answer = SessionDescription(SessionDescription.Type.ANSWER, sdp)
        val gen = generation
        pc.setRemoteDescription(object : SdpObserverAdapter("setPublisherRemoteDesc", errorSink(gen)) {
            override fun onSetSuccess() {
                super.onSetSuccess()
                if (gen != generation) return
                publisherRemoteDescriptionSet = true
                logger.info("Publisher remote description set successfully")
                drainPublisherCandidates()
            }
        }, answer)
    }

    /** Replays subscriber ICE candidates buffered before remote description was set. */
    private fun drainSubscriberCandidates() {
        val drained = subscriberPendingCandidates.toList()
        subscriberPendingCandidates.clear()
        drained.forEach { candidateJson -> applyIceCandidate("subscriber", candidateJson) }
    }

    /** Replays publisher ICE candidates buffered before remote description was set. */
    private fun drainPublisherCandidates() {
        val drained = publisherPendingCandidates.toList()
        publisherPendingCandidates.clear()
        drained.forEach { candidateJson -> applyIceCandidate("publisher", candidateJson) }
    }

    /** Returns the current subscriber-PC local SDP description, or null if none is set. */
    fun getLocalDescription(): String? =
        subscriberPc?.localDescription?.description

    /**
     * Adds a remote ICE candidate received from the server via WebSocket,
     * routed to the publisher or subscriber PC based on [pcType].
     *
     * If the target PC's remote description has not yet been applied, the
     * candidate is buffered (capped at [MAX_PENDING_CANDIDATES]) and replayed
     * on the next successful `setRemoteDescription`.
     *
     * @param pcType `"publisher"` or `"subscriber"` (matches the wire-format
     *   `pc_type` field on `voice_ice_candidate` events).
     * @param candidateJson JSON string in the format:
     *   `{"candidate":"...","sdpMLineIndex":0,"sdpMid":"..."}`
     */
    fun addIceCandidate(pcType: String, candidateJson: String, forGeneration: Long? = null) {
        // Under [disposeLock]: a teardown disposes the connection after this call, not during it.
        // A candidate meant for connections that were replaced since is not applied to new ones.
        synchronized(disposeLock) {
            if (forGeneration != null && forGeneration != generation) return
            applyIceCandidate(pcType, candidateJson)
        }
    }

    /**
     * [addIceCandidate] without [disposeLock]: for the replay of buffered
     * candidates, which runs in a WebRTC callback (no callback takes that lock).
     */
    private fun applyIceCandidate(pcType: String, candidateJson: String) {
        val pc: PeerConnection?
        val buffer: MutableList<String>
        val remoteSet: Boolean
        when (pcType) {
            "publisher" -> {
                pc = publisherPc
                buffer = publisherPendingCandidates
                remoteSet = publisherRemoteDescriptionSet
            }
            "subscriber" -> {
                pc = subscriberPc
                buffer = subscriberPendingCandidates
                remoteSet = subscriberRemoteDescriptionSet
            }
            else -> {
                logger.warning("Unknown pc_type: $pcType")
                return
            }
        }

        if (!remoteSet) {
            if (buffer.size >= MAX_PENDING_CANDIDATES) {
                logger.warning("ICE candidate buffer full for $pcType ($MAX_PENDING_CANDIDATES), dropping candidate")
                return
            }
            logger.fine("Buffering $pcType ICE candidate (remote description not yet set)")
            buffer.add(candidateJson)
            return
        }

        val target = pc ?: run {
            logger.warning("addIceCandidate called for $pcType but PC is null")
            return
        }

        try {
            val data = IceCandidateData.fromJson(candidateJson)
            val candidate = IceCandidate(data.sdpMid, data.sdpMLineIndex, data.candidate)
            target.addIceCandidate(candidate)
        } catch (e: Exception) {
            logger.log(Level.WARNING, "Failed to parse $pcType ICE candidate: $candidateJson", e)
            onError?.invoke("Failed to process ICE candidate: ${e.message}")
        }
    }

    // -- Video track management -----------------------------------------------

    /**
     * Removes a remote video track by its track ID.
     *
     * Called when a screen share stops — the track is removed from
     * [remoteVideoTracks] so the UI can clean up the renderer.
     */
    fun removeVideoTrack(trackId: String) {
        val updated = _remoteVideoTracks.value.toMutableMap()
        val removed = updated.remove(trackId)
        if (removed != null) {
            _remoteVideoTracks.value = updated
            logger.info("Remote video track removed: $trackId")
        }
    }

    // -- Audio control --------------------------------------------------------

    /**
     * Mutes or unmutes the microphone: the track of the current connections
     * is disabled (no audio is sent to peers), and every later track is
     * created from this state. Without a track (no call, or the connections
     * were closed for a rejoin) only the state is kept.
     *
     * `setEnabled` waits for WebRTC's signalling thread: call this while
     * holding none of the locks a WebRTC callback may take (see the class
     * comment).
     */
    fun setMuted(muted: Boolean) {
        synchronized(micLock) {
            isMuted = muted
            val track = localAudioTrack ?: return
            try {
                track.setEnabled(!muted)
            } catch (e: IllegalStateException) {
                // Disposed underneath us: nothing is captured through it any
                // more, and the next track is created from [isMuted].
                logger.warning("mute ignored: the microphone track is disposed")
            }
        }
    }

    /**
     * Enables or disables local audio.
     *
     * This is the inverse of [setMuted]: `setAudioEnabled(true)` is equivalent
     * to `setMuted(false)`.
     */
    fun setAudioEnabled(enabled: Boolean) {
        setMuted(!enabled)
    }

    // -- PeerConnection.Observer ----------------------------------------------

    private fun createSubscriberObserver(gen: Long) = object : PeerConnection.Observer {
        private val stale get() = gen != generation

        override fun onIceCandidate(candidate: IceCandidate) {
            if (stale) return
            val data = IceCandidateData(
                candidate = candidate.sdp,
                sdpMLineIndex = candidate.sdpMLineIndex,
                sdpMid = candidate.sdpMid
            )
            onSubscriberIceCandidate?.invoke(data.toJson())
        }

        override fun onTrack(transceiver: RtpTransceiver) {
            if (stale) return
            val track = transceiver.receiver.track() ?: return
            // Build a track key from the mid (maps to stream_id in SDP)
            val mid = transceiver.mid ?: track.id()
            when (track) {
                is AudioTrack -> {
                    val updated = _remoteAudioTracks.value.toMutableMap()
                    updated[track.id()] = track
                    _remoteAudioTracks.value = updated
                    logger.info("Remote audio track added: ${track.id()} (mid=$mid)")
                }
                is VideoTrack -> {
                    val updated = _remoteVideoTracks.value.toMutableMap()
                    updated[track.id()] = track
                    _remoteVideoTracks.value = updated
                    logger.info("Remote video track added: ${track.id()} (mid=$mid)")
                }
            }
            onTrackAdded?.invoke(track)
        }

        override fun onSignalingChange(state: PeerConnection.SignalingState?) {
            logger.info("Subscriber signaling state: $state")
        }

        override fun onIceConnectionChange(state: PeerConnection.IceConnectionState?) {
            logger.info("Subscriber ICE connection state: $state")
            if (stale) return
            // The "reconnecting" indication and "connected" follow the
            // publisher (the mic upload) only; a failed subscriber still
            // needs a rejoin. The caller checks the generation again.
            if (state == PeerConnection.IceConnectionState.FAILED) {
                logger.warning("Subscriber ICE failed")
                onIceTrouble?.invoke(IceTrouble.Failed, gen)
            }
        }

        override fun onIceConnectionReceivingChange(receiving: Boolean) {
            logger.info("Subscriber ICE connection receiving: $receiving")
        }

        override fun onIceGatheringChange(state: PeerConnection.IceGatheringState?) {
            logger.info("Subscriber ICE gathering state: $state")
        }

        override fun onIceCandidatesRemoved(candidates: Array<out IceCandidate>?) {
            logger.info("Subscriber ICE candidates removed: ${candidates?.size ?: 0}")
        }

        override fun onAddStream(stream: MediaStream?) {
            // Deprecated, using onTrack instead
        }

        override fun onRemoveStream(stream: MediaStream?) {
            // Deprecated
        }

        override fun onDataChannel(channel: DataChannel?) {
            // Not used for voice
        }

        override fun onRenegotiationNeeded() {
            logger.info("Subscriber renegotiation needed")
        }
    }

    private fun createPublisherObserver(gen: Long) = object : PeerConnection.Observer {
        private val stale get() = gen != generation

        override fun onIceCandidate(candidate: IceCandidate) {
            if (stale) return
            val data = IceCandidateData(
                candidate = candidate.sdp,
                sdpMLineIndex = candidate.sdpMLineIndex,
                sdpMid = candidate.sdpMid
            )
            onPublisherIceCandidate?.invoke(data.toJson())
        }

        override fun onTrack(transceiver: RtpTransceiver) {
            // Publisher PC is send-only — incoming tracks are unexpected.
            logger.info("Publisher onTrack ignored (publisher is send-only)")
        }

        override fun onSignalingChange(state: PeerConnection.SignalingState?) {
            logger.info("Publisher signaling state: $state")
        }

        override fun onIceConnectionChange(state: PeerConnection.IceConnectionState?) {
            logger.info("Publisher ICE connection state: $state")
            // Identity check and state change in one step with retirement:
            // a retired connection cannot publish CONNECTED afterwards.
            synchronized(pcLock) {
                if (stale) return
                afterIdentityCheckForTest?.invoke()
                _publisherLink.value = PublisherLink(gen, state.isConnected())
            }
            // Callers get the generation and drop troubles of retired connections.
            when (state) {
                PeerConnection.IceConnectionState.CONNECTED,
                PeerConnection.IceConnectionState.COMPLETED -> onIceTrouble?.invoke(IceTrouble.Recovered, gen)
                PeerConnection.IceConnectionState.FAILED -> {
                    logger.warning("Publisher ICE failed")
                    onIceTrouble?.invoke(IceTrouble.Failed, gen)
                }
                PeerConnection.IceConnectionState.DISCONNECTED -> {
                    logger.warning("Publisher ICE disconnected, may recover")
                    onIceTrouble?.invoke(IceTrouble.Disconnected, gen)
                }
                else -> {}
            }
        }

        override fun onIceConnectionReceivingChange(receiving: Boolean) {}

        override fun onIceGatheringChange(state: PeerConnection.IceGatheringState?) {}

        override fun onIceCandidatesRemoved(candidates: Array<out IceCandidate>?) {}

        override fun onAddStream(stream: MediaStream?) {}

        override fun onRemoveStream(stream: MediaStream?) {}

        override fun onDataChannel(channel: DataChannel?) {}

        override fun onRenegotiationNeeded() {
            logger.info("Publisher renegotiation needed")
        }
    }

    // -- Helpers --------------------------------------------------------------

    /**
     * Converts a Kaiku API [IceServer] to the WebRTC [PeerConnection.IceServer].
     */
    private fun IceServer.toRtcIceServer(): PeerConnection.IceServer {
        val builder = PeerConnection.IceServer.builder(urls)
        username?.let { builder.setUsername(it) }
        credential?.let { builder.setPassword(it) }
        return builder.createIceServer()
    }
}

/**
 * An ICE state change, see [WebRtcManager.onIceTrouble]. [Disconnected] and
 * [Recovered] come from the publisher only (the "reconnecting" indication
 * follows the mic upload); [Failed] from either connection.
 */
enum class IceTrouble { Disconnected, Failed, Recovered }

/** The publisher connection of [generation] is (not) ICE-connected. */
data class PublisherLink(val generation: Long, val connected: Boolean)

/**
 * The caller's session monitor: [runIfCurrent] runs the install step and
 * returns true only while the session is live, as one atomic step against the
 * session's end.
 */
fun interface SessionGuard {
    fun runIfCurrent(install: () -> Unit): Boolean

    companion object {
        val Always = SessionGuard { install -> install(); true }
    }
}

private fun PeerConnection.IceConnectionState?.isConnected(): Boolean =
    this == PeerConnection.IceConnectionState.CONNECTED ||
        this == PeerConnection.IceConnectionState.COMPLETED

/**
 * Base [SdpObserver] adapter that logs failures and propagates them via [onError].
 *
 * Override the specific success callback you need.
 */
private open class SdpObserverAdapter(
    private val label: String,
    private val onError: ((String) -> Unit)? = null
) : SdpObserver {
    private val logger = Logger.getLogger("SdpObserver")

    override fun onCreateSuccess(desc: SessionDescription) {}

    override fun onSetSuccess() {}

    override fun onCreateFailure(error: String?) {
        logger.warning("$label onCreateFailure: $error")
        onError?.invoke("SDP $label failed: $error")
    }

    override fun onSetFailure(error: String?) {
        logger.warning("$label onSetFailure: $error")
        onError?.invoke("SDP $label failed: $error")
    }
}
