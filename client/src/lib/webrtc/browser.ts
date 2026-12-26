/**
 * Browser Voice Adapter
 *
 * WebRTC implementation using browser APIs (RTCPeerConnection, getUserMedia)
 */

import type {
  VoiceAdapter,
  VoiceConnectionState,
  VoiceError,
  VoiceResult,
  VoiceAdapterEvents,
  AudioDeviceList,
  RemoteTrack,
  ScreenShareOptions,
  ScreenShareQuality,
  WebcamOptions,
  ConnectionMetrics,
  CapturedScreen,
} from "./types";
import { buildConnectionMetrics, deltaLossPercent } from "./types";
import { VOICE_JOIN_CANCELLED, type VoiceSessionHandle } from "./voiceSession";
import * as Sentry from "@sentry/browser";

/** Bitrate of a sent video, keyed by quality tier. */
const QUALITY_BITRATES: Record<ScreenShareQuality, number> = {
  low: 1_000_000, // 480p
  medium: 2_500_000, // 720p
  high: 4_000_000, // 1080p30
  premium: 6_000_000, // 1080p60
};


/**
 * The camera is sent as one stream (no layers): the server does not
 * forward simulcast layers yet. Simulcast returns with its layer forwarding.
 */
function webcamEncodings(bitrate: number, framerate: number = 30): RTCRtpEncodingParameters[] {
  return [{ maxBitrate: bitrate, scaleResolutionDownBy: 1.0, maxFramerate: framerate }];
}

/** A published video, as the owner names it (`streamId` null: the camera). */
interface SentVideo {
  kind: "screen" | "webcam";
  streamId: string | null;
}

/** A screen capture; senders are set once it is published. */
interface ScreenShareEntry {
  stream: MediaStream;
  videoSender: RTCRtpSender | null;
  audioSender: RTCRtpSender | null;
}

/** HTMLAudioElement extended with the non-standard setSinkId API (Chrome/Edge). */
type AudioElementWithSinkId = HTMLAudioElement & {
  setSinkId(id: string): Promise<void>;
};

/**
 * Maximum number of ICE candidates buffered per PeerConnection while waiting
 * for `setRemoteDescription` to complete. Bounded to prevent unbounded memory
 * growth from a misbehaving or malicious server.
 */
const MAX_PENDING_CANDIDATES = 100;

/** How long a publisher offer waits for its answer (the native client's deadline too). */
const OFFER_ANSWER_TIMEOUT_MS = 10_000;
/**
 * How long the one retry after a failed offer waits. Long enough that a
 * server which answers late still gets the retry through: its late answer
 * to the withdrawn offer is recognised and the retry keeps waiting.
 */
const OFFER_RETRY_TIMEOUT_MS = 20_000;

/**
 * Adapter state for a publisher `connectionState` (A8). A short ICE outage
 * (`disconnected`) keeps every media element and reports `reconnecting`;
 * only `closed` ends the call. `failed` also reports `reconnecting`, with
 * `lost` set so the store starts the rejoin flow (C32).
 */
export function mapPublisherState(state: RTCPeerConnectionState): {
  state: VoiceConnectionState;
  lost: boolean;
} {
  switch (state) {
    case "connected":
      return { state: "connected", lost: false };
    case "disconnected":
      return { state: "reconnecting", lost: false };
    case "failed":
      return { state: "reconnecting", lost: true };
    case "closed":
      return { state: "disconnected", lost: false };
    default:
      return { state: "connecting", lost: false };
  }
}

/**
 * Bundled peer-connection state: the PC itself plus the flag/queue needed to
 * buffer ICE candidates that arrive before the remote description is applied.
 *
 * Restrictive-NAT deployments can deliver trickle ICE candidates before the
 * SDP answer/offer is applied; adding them pre-SRD throws `InvalidStateError`
 * and silently breaks connectivity. Buffering here, then draining on SRD
 * completion, closes that race.
 */
interface PcState {
  pc: RTCPeerConnection;
  remoteDescriptionSet: boolean;
  pendingCandidates: RTCIceCandidateInit[];
}

/**
 * One voice session of the adapter: what the join with `handle` acquired.
 * Only that join adds to it, and only `leave`/`teardown` with the same
 * handle (or a failing join itself) releases it.
 */
interface BrowserSession {
  readonly handle: VoiceSessionHandle;
  stream: MediaStream | null;
  publisher: PcState | null;
  subscriber: PcState | null;
  /** `voice_join` was handed to the socket: ending it owes a `voice_leave`. */
  joinSent: boolean;
  /** Ended: a join step that resumes now releases what it got and stops. */
  ended: boolean;
  /** Deadline of this session's outstanding publisher offer. */
  offerDeadline: ReturnType<typeof setTimeout> | null;
  /** Publisher offers that failed in a row (refused, no answer, not sent). */
  failedOffers: number;
  /**
   * An offer was withdrawn at its deadline: its answer may still come and
   * meet the retry. One refused answer is taken as that one and ignored.
   */
  lateAnswerOwed: boolean;
  /** The retry failed too: the connection was reported lost, nothing more is offered. */
  givenUp: boolean;
}

export class BrowserVoiceAdapter implements VoiceAdapter {
  private state: VoiceConnectionState = "disconnected";
  private channelId: string | null = null;
  /**
   * The open session. The fields below (`localStream`, the peer
   * connections, VAD, shares, webcam) are this session's and are only
   * installed while it is open.
   */
  private session: BrowserSession | null = null;
  private muted = false;
  private deafened = false;
  private noiseSuppression = true;

  // WebRTC — dual PeerConnection model with ICE candidate buffering
  private publisherState: PcState | null = null;
  private subscriberState: PcState | null = null;
  private localStream: MediaStream | null = null;
  private remoteStreams = new Map<string, MediaStream>();

  // Screen share state — keyed by streamId for multi-stream support
  // A capture is held from `captureScreen` on; its senders exist only once
  // it is published (after the server accepted the share, C30).
  private screenShares: Map<string, ScreenShareEntry> = new Map();

  // Webcam state
  private webcamStream: MediaStream | null = null;
  private webcamSender: RTCRtpSender | null = null;
  private webcamQuality: ScreenShareQuality = "medium";

  // Mic test
  private micTestStream: MediaStream | null = null;
  private micTestAnalyser: AnalyserNode | null = null;
  private audioContext: AudioContext | null = null;

  // Voice Activity Detection (VAD)
  private vadAnalyser: AnalyserNode | null = null;
  private vadAudioContext: AudioContext | null = null;
  private vadInterval: number | null = null;

  // VAD gating — actually mute/unmute audio based on detected speech
  private vadEnabled = false;
  private vadThreshold = 0.5; // 0.0–1.0, maps to 0–100 internal level
  private vadSpeaking = false;
  private vadHoldTimeout: number | null = null;
  private vadMonitorTrack: MediaStreamTrack | null = null; // cloned track for analysis
  private static readonly VAD_HOLD_MS = 300; // hold audio open after speech stops

  // Event handlers
  private eventHandlers: Partial<VoiceAdapterEvents> = {};

  // Selected devices
  private inputDeviceId: string | null = null;
  // Speaker for remote audio (setSinkId); null = browser default output.
  // Remembered so elements created after the choice (later peers) use it.
  private outputDeviceId: string | null = null;

  // Metrics tracking for delta calculation
  private prevStats: {
    lost: number;
    received: number;
    timestamp: number;
  } | null = null;

  // Voice join start time for timing breadcrumb
  private joinStartTime = 0;

  // Negotiation lock to prevent concurrent offers on the publisher PC
  private isNegotiating = false;
  private pendingNegotiation = false;
  /** Published videos no offer has carried yet. */
  private unsentVideos: SentVideo[] = [];
  /** Published videos the outstanding offer carries (ended if its answer is refused). */
  private videosInOffer: SentVideo[] = [];

  constructor() {
    console.log("[BrowserVoiceAdapter] Initialized");
  }

  // Lifecycle methods

  async join(handle: VoiceSessionHandle): Promise<VoiceResult<VoiceSessionHandle>> {
    const channelId = handle.channelId;
    console.log(`[BrowserVoiceAdapter] Joining channel: ${channelId}`);

    // A session that is still open is not this join's to reuse or clobber:
    // it ends first, by its own handle, without a message to the server.
    if (this.session) {
      console.log("[BrowserVoiceAdapter] Ending the previous session first");
      this.endSession(this.session);
    }

    const session: BrowserSession = {
      handle,
      stream: null,
      publisher: null,
      subscriber: null,
      joinSent: false,
      ended: false,
      offerDeadline: null,
      failedOffers: 0,
      lateAnswerOwed: false,
      givenUp: false,
    };
    this.session = session;
    const cancelled = (): VoiceResult<VoiceSessionHandle> => {
      console.log("[BrowserVoiceAdapter] Join cancelled (session ended)");
      return { ok: false, error: { ...VOICE_JOIN_CANCELLED } };
    };

    try {
      this.joinStartTime = Date.now();
      this.channelId = channelId;
      this.setState("requesting_media", handle);

      // Get microphone access. The prompt can stay open for any length of
      // time: a stream granted after the session ended is stopped at once.
      let stream: MediaStream;
      try {
        stream = await this.getMicStream(this.inputDeviceId);
      } catch (err) {
        if (session.ended) return cancelled();
        if (!this.inputDeviceId || !this.isDeviceGoneError(err)) throw err;
        // The remembered device is unplugged or its id rotated: forget it
        // and use the system default so the call still has a microphone.
        console.warn("[BrowserVoiceAdapter] Input device unavailable, using default:", err);
        this.inputDeviceId = null;
        stream = await this.getMicStream(null);
      }
      if (session.ended) {
        stream.getTracks().forEach((track) => track.stop());
        return cancelled();
      }
      session.stream = stream;
      this.localStream = stream;
      console.log("[BrowserVoiceAdapter] Got local stream");
      // The adapter is reused across calls and keeps its mute state (and
      // push-to-talk rests muted); a fresh track starts enabled, so apply the
      // gating before the track is published.
      this.updateTrackEnabled();

      this.setState("connecting", handle);

      // Fetch ICE servers (STUN + TURN) from the API
      const config = await this.fetchIceConfig();
      if (session.ended) return cancelled();

      // Create dual PeerConnections with bundled state for ICE buffering
      const publisher: PcState = {
        pc: new RTCPeerConnection(config),
        remoteDescriptionSet: false,
        pendingCandidates: [],
      };
      const subscriber: PcState = {
        pc: new RTCPeerConnection(config),
        remoteDescriptionSet: false,
        pendingCandidates: [],
      };
      session.publisher = publisher;
      session.subscriber = subscriber;
      this.publisherState = publisher;
      this.subscriberState = subscriber;
      this.setupPublisherPC(session);
      this.setupSubscriberPC(session);

      console.log(
        "[BrowserVoiceAdapter] Dual PeerConnections created, sending voice_join",
      );

      // Ensure WebSocket is connected before sending
      const { wsSend, wsStatus, wsConnect } = await import("@/lib/tauri");
      if (session.ended) return cancelled();

      // Check WebSocket status
      let status = await wsStatus();
      if (session.ended) return cancelled();
      console.log("[BrowserVoiceAdapter] WebSocket status:", status);

      // If disconnected, try to connect
      if (status.type === "disconnected") {
        console.log(
          "[BrowserVoiceAdapter] WebSocket disconnected, attempting to connect...",
        );
        try {
          await wsConnect();
          status = await wsStatus();
          console.log("[BrowserVoiceAdapter] WebSocket reconnected:", status);
        } catch (err) {
          if (session.ended) return cancelled();
          console.error(
            "[BrowserVoiceAdapter] Failed to connect WebSocket:",
            err,
          );
          throw new Error(
            "Failed to connect to server. Please refresh the page.",
            { cause: err },
          );
        }
        if (session.ended) return cancelled();
      }

      // Wait for WebSocket to be connected (with timeout)
      let attempts = 0;
      const maxAttempts = 30; // 3 seconds max
      while (attempts < maxAttempts && status.type !== "connected") {
        if (status.type === "disconnected") {
          throw new Error("WebSocket disconnected unexpectedly.");
        }
        await new Promise((resolve) => setTimeout(resolve, 100));
        if (session.ended) return cancelled();
        status = await wsStatus();
        if (session.ended) return cancelled();
        attempts++;
      }

      if (status.type !== "connected") {
        throw new Error("WebSocket connection timeout. Status: " + status.type);
      }

      // Last check before anything reaches the server: no voice_join may
      // leave this window for a session that was ended.
      if (session.ended) return cancelled();
      console.log("[BrowserVoiceAdapter] WebSocket ready, sending voice_join");

      // Send voice_join message to server. Marked before the send, so a
      // session ended while it is on its way still owes the server a leave.
      session.joinSent = true;
      await wsSend({
        type: "voice_join",
        channel_id: channelId,
      });
      // In the turn of the send: no answer can have arrived yet.
      this.eventHandlers.onJoinSent?.(handle);
      // Ended while sending: the leave that ended it follows the join on
      // the same socket, and it already released the local resources.
      if (session.ended) return cancelled();

      // Add mic track to publisherPC — this triggers onnegotiationneeded
      // which creates and sends the publisher offer automatically
      stream.getTracks().forEach((track) => {
        publisher.pc.addTrack(track, stream);
      });

      console.log("[BrowserVoiceAdapter] Mic tracks added, publisher offer will be sent via onnegotiationneeded");

      return { ok: true, value: handle };
    } catch (err) {
      if (session.ended) return cancelled();
      console.error("[BrowserVoiceAdapter] Error during join:", err);
      // The join failed: its own session ends here, nothing is left of it.
      this.endSession(session);
      return { ok: false, error: this.mapMediaError(err) };
    }
  }

  async leave(handle: VoiceSessionHandle): Promise<VoiceResult<void>> {
    console.log("[BrowserVoiceAdapter] Leaving voice");
    const session = this.sessionOf(handle);
    if (!session) return { ok: true, value: undefined };

    // Everything local is released first and in one go; what follows only
    // tells the server and reads nothing but the ended session's own data.
    const owesLeave = session.joinSent;
    this.endSession(session);
    if (owesLeave) {
      try {
        // Best effort: with the socket down the server already dropped the
        // peer with the old socket.
        const { wsSend } = await import("@/lib/tauri");
        await wsSend({
          type: "voice_leave",
          channel_id: handle.channelId,
        });
      } catch (err) {
        console.warn("[BrowserVoiceAdapter] voice_leave not sent:", err);
      }
    }
    return { ok: true, value: undefined };
  }

  async teardown(handle: VoiceSessionHandle): Promise<VoiceResult<void>> {
    console.log("[BrowserVoiceAdapter] Tearing down voice without signalling");
    const session = this.sessionOf(handle);
    if (session) this.endSession(session);
    return { ok: true, value: undefined };
  }

  async probePublisher(handle: VoiceSessionHandle): Promise<boolean> {
    const pc = this.sessionOf(handle)?.publisher?.pc;
    if (!pc) return false;
    // The object's own state, not the last event this adapter saw.
    const ice = pc.iceConnectionState as RTCIceConnectionState | undefined;
    return (
      pc.connectionState === "connected" &&
      (ice === undefined || ice === "connected" || ice === "completed")
    );
  }

  /** Whether `session` is still the adapter's open session. */
  private holds(session: BrowserSession): boolean {
    return !session.ended && this.session === session;
  }

  /** The open session `handle` names, if this adapter still has it. */
  private sessionOf(handle: VoiceSessionHandle): BrowserSession | null {
    const session = this.session;
    return session && !session.ended && session.handle.token === handle.token
      ? session
      : null;
  }

  /**
   * End `session`: release exactly what it holds, synchronously. A join
   * step of this session that is still waiting stops when it resumes.
   * Reports `disconnected` for this session only.
   */
  private endSession(session: BrowserSession): void {
    if (session.ended) return;
    session.ended = true;
    this.clearOfferDeadline(session);
    if (this.session === session) {
      // The adapter-wide fields (stream, connections, VAD, shares, webcam)
      // are this session's: they go with it.
      if (this.webcamStream) this.cleanupWebcamState();
      this.cleanup();
      this.session = null;
      this.channelId = null;
      this.prevStats = null;
      this.state = "disconnected";
    } else {
      // Not installed in the adapter (never the case for an open session,
      // kept so a session can always release what it recorded).
      session.stream?.getTracks().forEach((track) => track.stop());
      session.publisher?.pc.close();
      session.subscriber?.pc.close();
    }
    session.stream = null;
    session.publisher = null;
    session.subscriber = null;
    this.eventHandlers.onStateChange?.("disconnected", session.handle);
  }

  // Audio control

  async setMute(muted: boolean): Promise<VoiceResult<void>> {
    console.log(`[BrowserVoiceAdapter] Set mute: ${muted}`);

    this.muted = muted;
    this.updateTrackEnabled();

    // Notify server
    if (this.channelId) {
      const { wsSend } = await import("@/lib/tauri");
      await wsSend({
        type: muted ? "voice_mute" : "voice_unmute",
        channel_id: this.channelId,
      });
    }

    this.eventHandlers.onLocalMuteChange?.(muted);

    return { ok: true, value: undefined };
  }

  async setDeafen(deafened: boolean): Promise<VoiceResult<void>> {
    console.log(`[BrowserVoiceAdapter] Set deafen: ${deafened}`);

    this.deafened = deafened;

    // Also mute when deafened
    if (deafened) {
      await this.setMute(true);
    }

    // Mute all remote streams
    this.remoteStreams.forEach((stream) => {
      stream.getAudioTracks().forEach((track) => {
        track.enabled = !deafened;
      });
    });

    return { ok: true, value: undefined };
  }

  async setNoiseSuppression(enabled: boolean): Promise<VoiceResult<void>> {
    console.log(`[BrowserVoiceAdapter] Set noise suppression: ${enabled}`);
    this.noiseSuppression = enabled;

    // Apply to current track if active
    if (this.localStream) {
      const track = this.localStream.getAudioTracks()[0];
      if (track) {
        try {
          await track.applyConstraints({
            noiseSuppression: enabled,
            echoCancellation: true, // Keep echo cancellation on
            autoGainControl: true,
          });
          console.log(
            "[BrowserVoiceAdapter] Applied constraints to active track",
          );
        } catch (err) {
          console.warn(
            "[BrowserVoiceAdapter] Failed to apply constraints, restarting stream needed:",
            err,
          );
          // If applyConstraints fails (some browsers), we might need to restart the stream
          // For now, we accept best-effort or require rejoin/device switch
        }
      }
    }

    return { ok: true, value: undefined };
  }

  setVadConfig(enabled: boolean, threshold: number): void {
    console.log(
      `[BrowserVoiceAdapter] VAD config: enabled=${enabled}, threshold=${threshold}`,
    );

    // Cancel any pending hold timer from a previous VAD session so a stale
    // callback doesn't flip vadSpeaking after the config change.
    this.clearVadHold();

    this.vadEnabled = enabled;
    this.vadThreshold = threshold;

    // Immediately apply the correct track state for the new config
    if (this.localStream) {
      this.vadSpeaking = false;
      this.updateTrackEnabled();
    }
  }

  /**
   * Update audio track enabled state based on mute + VAD gating.
   * Track is enabled only when: not muted AND (VAD disabled OR currently speaking).
   */
  private updateTrackEnabled(): void {
    if (!this.localStream) return;
    const enabled =
      !this.muted && (!this.vadEnabled || this.vadSpeaking);
    this.localStream.getAudioTracks().forEach((track) => {
      track.enabled = enabled;
    });
  }

  // Signaling — dual PeerConnection model

  async handlePublisherAnswer(
    channelId: string,
    sdp: string,
  ): Promise<VoiceResult<void>> {
    console.log(
      `[BrowserVoiceAdapter] Handling publisher answer for channel: ${channelId}`,
    );

    const state = this.publisherState;
    if (!state) {
      return {
        ok: false,
        error: { type: "not_connected" },
      };
    }

    if (this.channelId !== channelId) {
      return {
        ok: false,
        error: {
          type: "server_rejected",
          code: "WRONG_CHANNEL",
          message: `Received publisher answer for wrong channel: ${channelId}`,
        },
      };
    }

    const session = this.session;

    // No offer is outstanding (for example its deadline passed and it was
    // withdrawn, or the next offer is still being made): the answer belongs
    // to no offer and changes nothing.
    if (state.pc.signalingState === "stable") {
      if (session) session.lateAnswerOwed = false;
      console.warn("[BrowserVoiceAdapter] Publisher answer without an outstanding offer ignored");
      return { ok: true, value: undefined };
    }

    // Reset buffering flags for this negotiation — any candidates queued from
    // a prior session or stale renegotiation must not be reused.
    state.remoteDescriptionSet = false;
    state.pendingCandidates = [];

    try {
      await state.pc.setRemoteDescription(
        new RTCSessionDescription({ type: "answer", sdp }),
      );
      console.log("[BrowserVoiceAdapter] Publisher answer applied");

      // Mark remote description applied and drain any buffered candidates.
      state.remoteDescriptionSet = true;
      const candidates = state.pendingCandidates.splice(0);
      for (const candidate of candidates) {
        try {
          await state.pc.addIceCandidate(new RTCIceCandidate(candidate));
        } catch (err) {
          console.warn(
            "[BrowserVoiceAdapter] Drained publisher ICE candidate failed:",
            err,
          );
        }
      }
      if (candidates.length > 0) {
        console.log(
          `[BrowserVoiceAdapter] Drained ${candidates.length} buffered publisher ICE candidate(s)`,
        );
      }

      // The offer is answered: its deadline and the row of failures end.
      if (session) {
        this.clearOfferDeadline(session);
        session.failedOffers = 0;
        session.lateAnswerOwed = false;
      }

      // Release negotiation lock
      this.isNegotiating = false;
      this.videosInOffer = [];

      // Drain pending negotiation
      if (this.pendingNegotiation) {
        this.pendingNegotiation = false;
        state.pc.dispatchEvent(new Event("negotiationneeded"));
      }

      return { ok: true, value: undefined };
    } catch (err) {
      if (session?.lateAnswerOwed) {
        // The late answer to the offer withdrawn at its deadline met the
        // retry and was refused: the retry keeps waiting for its own.
        session.lateAnswerOwed = false;
        console.warn("[BrowserVoiceAdapter] Late answer to a withdrawn offer ignored");
        return { ok: true, value: undefined };
      }
      if (session) await this.offerFailed(state, session, false);
      else await this.withdrawRefusedOffer(state);
      return {
        ok: false,
        error: {
          type: "connection_failed",
          reason: err instanceof Error ? err.message : String(err),
          retriable: true,
        },
      };
    }
  }

  /**
   * The server's answer could not be applied: withdraw the local offer so
   * the connection is usable again, end the videos that offer carried
   * through the owner's stop path (`not_sent`: the server is told, the
   * person sees why), then send what is still queued.
   */
  private async withdrawRefusedOffer(state: PcState): Promise<void> {
    if (state.pc.signalingState === "have-local-offer") {
      try {
        await state.pc.setLocalDescription({ type: "rollback" });
      } catch (err) {
        console.warn("[BrowserVoiceAdapter] Publisher offer could not be withdrawn:", err);
      }
    }
    this.isNegotiating = false;
    const failed = this.videosInOffer;
    this.videosInOffer = [];
    for (const video of failed) {
      const stillSent =
        video.kind === "webcam"
          ? this.webcamSender !== null
          : !!(video.streamId && this.screenShares.get(video.streamId)?.videoSender);
      if (stillSent) this.eventHandlers.onLocalMediaEnded?.(video.kind, video.streamId, "not_sent");
    }
    if (this.pendingNegotiation && this.publisherState === state && !this.session?.givenUp) {
      this.pendingNegotiation = false;
      state.pc.dispatchEvent(new Event("negotiationneeded"));
    }
  }

  /**
   * An offer of `session` failed: its answer was refused, its deadline
   * passed, or it could not be sent. The first failure withdraws it; the
   * browser then offers again by itself, and that offer is the one retry
   * (with the longer deadline). A second failure in a row gives the
   * connection up: it is withdrawn, reported lost, and nothing more is
   * offered on this session.
   */
  private async offerFailed(
    state: PcState,
    session: BrowserSession,
    answerMayFollow: boolean,
  ): Promise<void> {
    this.clearOfferDeadline(session);
    session.failedOffers += 1;
    if (session.failedOffers < 2) {
      session.lateAnswerOwed = answerMayFollow;
      await this.withdrawRefusedOffer(state);
      return;
    }
    session.givenUp = true;
    session.lateAnswerOwed = false;
    await this.withdrawRefusedOffer(state);
    if (!this.holds(session)) return;
    console.warn("[BrowserVoiceAdapter] Publisher offers failed twice in a row; connection lost");
    this.eventHandlers.onError?.(
      {
        type: "connection_failed",
        reason: "Publisher offer got no usable answer",
        retriable: true,
      },
      session.handle,
    );
    this.eventHandlers.onConnectionLost?.(session.handle);
  }

  /** Start the deadline of the offer `session` just made on `state`. */
  private armOfferDeadline(state: PcState, session: BrowserSession): void {
    this.clearOfferDeadline(session);
    const ms = session.failedOffers === 0 ? OFFER_ANSWER_TIMEOUT_MS : OFFER_RETRY_TIMEOUT_MS;
    const timer = setTimeout(() => {
      // A deadline of an earlier offer or of an ended session does nothing.
      if (session.offerDeadline !== timer || !this.holds(session) || this.publisherState !== state) {
        return;
      }
      session.offerDeadline = null;
      console.warn("[BrowserVoiceAdapter] Publisher offer got no answer in time; withdrawn");
      void this.offerFailed(state, session, true);
    }, ms);
    session.offerDeadline = timer;
  }

  private clearOfferDeadline(session: BrowserSession): void {
    if (session.offerDeadline !== null) clearTimeout(session.offerDeadline);
    session.offerDeadline = null;
  }

  /** A video left the connection: no offer reports it any more. */
  private forgetSentVideo(kind: SentVideo["kind"], streamId: string | null): void {
    const other = (v: SentVideo) => v.kind !== kind || v.streamId !== streamId;
    this.unsentVideos = this.unsentVideos.filter(other);
    this.videosInOffer = this.videosInOffer.filter(other);
  }

  async handleSubscriberOffer(
    channelId: string,
    sdp: string,
  ): Promise<VoiceResult<string>> {
    console.log(
      `[BrowserVoiceAdapter] Handling subscriber offer for channel: ${channelId}`,
    );

    const state = this.subscriberState;
    if (!state) {
      return {
        ok: false,
        error: { type: "not_connected" },
      };
    }

    if (this.channelId !== channelId) {
      return {
        ok: false,
        error: {
          type: "server_rejected",
          code: "WRONG_CHANNEL",
          message: `Received subscriber offer for wrong channel: ${channelId}`,
        },
      };
    }

    // Reset buffering flags for this negotiation — any candidates queued from
    // a prior session or stale renegotiation must not be reused.
    state.remoteDescriptionSet = false;
    state.pendingCandidates = [];

    try {
      await state.pc.setRemoteDescription(
        new RTCSessionDescription({ type: "offer", sdp }),
      );

      // Mark remote description applied and drain any buffered candidates.
      state.remoteDescriptionSet = true;
      const candidates = state.pendingCandidates.splice(0);
      for (const candidate of candidates) {
        try {
          await state.pc.addIceCandidate(new RTCIceCandidate(candidate));
        } catch (err) {
          console.warn(
            "[BrowserVoiceAdapter] Drained subscriber ICE candidate failed:",
            err,
          );
        }
      }
      if (candidates.length > 0) {
        console.log(
          `[BrowserVoiceAdapter] Drained ${candidates.length} buffered subscriber ICE candidate(s)`,
        );
      }

      const answer = await state.pc.createAnswer();
      await state.pc.setLocalDescription(answer);

      console.log("[BrowserVoiceAdapter] Subscriber answer created");

      const answerSdp = answer.sdp;
      if (!answerSdp) {
        return {
          ok: false,
          error: {
            type: "connection_failed" as const,
            reason: "Browser returned empty SDP answer",
            retriable: true,
          },
        };
      }
      return { ok: true, value: answerSdp };
    } catch (err) {
      return {
        ok: false,
        error: {
          type: "connection_failed",
          reason: err instanceof Error ? err.message : String(err),
          retriable: true,
        },
      };
    }
  }

  async handleIceCandidate(
    channelId: string,
    candidate: string,
    pcType: string = "publisher",
  ): Promise<VoiceResult<void>> {
    const startTime = performance.now();

    const state =
      pcType === "subscriber" ? this.subscriberState : this.publisherState;

    if (!state) {
      console.warn(
        `[BrowserVoiceAdapter] No ${pcType} peer connection for ICE candidate`,
      );
      return {
        ok: false,
        error: { type: "not_connected" },
      };
    }

    if (this.channelId !== channelId) {
      console.warn(
        `[BrowserVoiceAdapter] ICE candidate for wrong channel: ${channelId}`,
      );
      return {
        ok: false,
        error: {
          type: "server_rejected",
          code: "WRONG_CHANNEL",
          message: `Received ICE candidate for wrong channel: ${channelId}`,
        },
      };
    }

    try {
      const candidateInit: RTCIceCandidateInit = JSON.parse(candidate);

      // Buffer until `setRemoteDescription` completes. On restrictive NATs the
      // server's ICE candidates can arrive before the SDP answer/offer is
      // applied; adding them early throws InvalidStateError and silently
      // breaks the connection.
      if (!state.remoteDescriptionSet) {
        if (state.pendingCandidates.length >= MAX_PENDING_CANDIDATES) {
          console.warn(
            `[BrowserVoiceAdapter] ICE candidate buffer full for ${pcType} (${MAX_PENDING_CANDIDATES} queued), dropping candidate`,
          );
          return { ok: true, value: undefined };
        }
        state.pendingCandidates.push(candidateInit);
        const elapsed = performance.now() - startTime;
        console.log(
          `[BrowserVoiceAdapter] ICE candidate (${pcType}) buffered — remote description not yet set (${elapsed.toFixed(2)}ms, ${state.pendingCandidates.length} pending)`,
        );
        return { ok: true, value: undefined };
      }

      await state.pc.addIceCandidate(new RTCIceCandidate(candidateInit));

      const elapsed = performance.now() - startTime;
      console.log(
        `[BrowserVoiceAdapter] ICE candidate (${pcType}) added successfully (${elapsed.toFixed(2)}ms)`,
      );

      return { ok: true, value: undefined };
    } catch (err) {
      const elapsed = performance.now() - startTime;
      console.error(
        `[BrowserVoiceAdapter] Failed to add ICE candidate (${pcType}) after ${elapsed.toFixed(2)}ms:`,
        err,
      );

      return {
        ok: false,
        error: {
          type: "ice_failed",
          message: err instanceof Error ? err.message : String(err),
        },
      };
    }
  }

  // State methods

  getState(): VoiceConnectionState {
    return this.state;
  }

  getChannelId(): string | null {
    return this.channelId;
  }

  isMuted(): boolean {
    return this.muted;
  }

  isDeafened(): boolean {
    return this.deafened;
  }

  isNoiseSuppressionEnabled(): boolean {
    return this.noiseSuppression;
  }

  async getConnectionMetrics(): Promise<ConnectionMetrics | null> {
    if (!this.publisherState) return null;

    try {
      // RTT comes from the publisher PC's candidate-pair stats
      const pubStats = await this.publisherState.pc.getStats();
      let latency = 0;
      let jitter = 0;
      let totalLost = 0;
      let totalReceived = 0;

      pubStats.forEach((report) => {
        if (report.type === "candidate-pair" && report.state === "succeeded") {
          latency = (report.currentRoundTripTime ?? 0) * 1000;
        }
      });

      // Inbound audio stats come from the subscriber PC (incoming tracks)
      if (this.subscriberState) {
        const subStats = await this.subscriberState.pc.getStats();
        subStats.forEach((report) => {
          if (report.type === "inbound-rtp" && report.kind === "audio") {
            totalLost += report.packetsLost ?? 0;
            totalReceived += report.packetsReceived ?? 0;
            jitter = Math.max(jitter, (report.jitter ?? 0) * 1000);
          }
        });
      }

      const now = Date.now();
      const packetLoss = deltaLossPercent(
        this.prevStats,
        totalLost,
        totalReceived,
      );
      this.prevStats = {
        lost: totalLost,
        received: totalReceived,
        timestamp: now,
      };

      return buildConnectionMetrics(latency, packetLoss, jitter, now);
    } catch (err) {
      console.warn("Failed to extract metrics:", err);
      return null;
    }
  }

  setEventHandlers(handlers: Partial<VoiceAdapterEvents>): void {
    this.eventHandlers = { ...this.eventHandlers, ...handlers };
  }

  // Microphone test

  async startMicTest(deviceId?: string): Promise<VoiceResult<void>> {
    console.log("[BrowserVoiceAdapter] Starting mic test");

    try {
      // Stop any existing test
      await this.stopMicTest();

      // Get microphone stream
      const constraints: MediaStreamConstraints = {
        audio: deviceId ? { deviceId: { exact: deviceId } } : true,
      };
      this.micTestStream =
        await navigator.mediaDevices.getUserMedia(constraints);

      // Set up audio analysis for level metering
      this.audioContext = new AudioContext();
      const source = this.audioContext.createMediaStreamSource(
        this.micTestStream,
      );
      this.micTestAnalyser = this.audioContext.createAnalyser();
      this.micTestAnalyser.fftSize = 256;
      source.connect(this.micTestAnalyser);

      return { ok: true, value: undefined };
    } catch (err) {
      return { ok: false, error: this.mapMediaError(err) };
    }
  }

  async stopMicTest(): Promise<VoiceResult<void>> {
    console.log("[BrowserVoiceAdapter] Stopping mic test");

    if (this.micTestStream) {
      this.micTestStream.getTracks().forEach((track) => track.stop());
      this.micTestStream = null;
    }
    if (this.audioContext) {
      await this.audioContext.close();
      this.audioContext = null;
    }
    this.micTestAnalyser = null;
    return { ok: true, value: undefined };
  }

  getMicTestLevel(): number {
    if (!this.micTestAnalyser) return 0;

    const dataArray = new Uint8Array(this.micTestAnalyser.frequencyBinCount);
    this.micTestAnalyser.getByteFrequencyData(dataArray);

    // Calculate RMS volume
    const sum = dataArray.reduce((acc, val) => acc + val, 0);
    const average = sum / dataArray.length;

    // Normalize to 0-100
    return Math.min(100, Math.round((average / 255) * 100 * 2));
  }

  // Device enumeration

  /**
   * Enumerate devices WITHOUT prompting for the microphone. Until the user
   * has granted permission browsers return empty labels; `labelsAvailable`
   * is then false and the UI offers an explicit "show device names" action
   * ({@link requestDeviceLabels}).
   */
  async getAudioDevices(): Promise<VoiceResult<AudioDeviceList>> {
    try {
      const devices = await navigator.mediaDevices.enumerateDevices();
      return { ok: true, value: this.toDeviceList(devices) };
    } catch (err) {
      return { ok: false, error: this.mapMediaError(err) };
    }
  }

  /** Request mic permission once (explicit user action) to unlock labels. */
  async requestDeviceLabels(): Promise<VoiceResult<AudioDeviceList>> {
    try {
      const stream = await navigator.mediaDevices.getUserMedia({ audio: true });
      try {
        // Enumerate while the tracks are live: a one-time grant (Firefox)
        // is tied to them and labels vanish again once they are stopped.
        return await this.getAudioDevices();
      } finally {
        stream.getTracks().forEach((t) => t.stop());
      }
    } catch (err) {
      return { ok: false, error: this.mapMediaError(err) };
    }
  }

  private toDeviceList(devices: MediaDeviceInfo[]): AudioDeviceList {
    const toDevice = (d: MediaDeviceInfo) => ({
      deviceId: d.deviceId,
      // Empty when permission is missing; the UI substitutes a generic name.
      label: d.label,
      isDefault: d.deviceId === "default",
    });
    const audio = devices.filter(
      (d) => d.kind === "audioinput" || d.kind === "audiooutput",
    );
    const labelsAvailable = audio.every((d) => d.label !== "");
    // Without permission browsers expose placeholder entries with an empty
    // id that can't be selected; leave those out.
    const usable = (kind: string) =>
      devices.filter((d) => d.kind === kind && d.deviceId !== "").map(toDevice);
    return {
      inputs: usable("audioinput"),
      outputs: usable("audiooutput"),
      labelsAvailable,
    };
  }

  /** getUserMedia for the microphone, optionally pinned to one device. */
  private getMicStream(deviceId: string | null): Promise<MediaStream> {
    return navigator.mediaDevices.getUserMedia({
      audio: {
        deviceId: deviceId ? { exact: deviceId } : undefined,
        noiseSuppression: this.noiseSuppression,
        echoCancellation: true,
        autoGainControl: true,
      },
    });
  }

  /** True when a pinned device can't be opened (unplugged / id rotated). */
  private isDeviceGoneError(err: unknown): boolean {
    const name = (err as { name?: string } | null)?.name;
    return (
      name === "OverconstrainedError" ||
      name === "NotFoundError" ||
      name === "DevicesNotFoundError"
    );
  }

  async setInputDevice(deviceId: string): Promise<VoiceResult<void>> {
    console.log(`[BrowserVoiceAdapter] Setting input device: ${deviceId}`);

    // If already in a call, restart the stream with the new device
    if (this.localStream && this.publisherState) {
      const session = this.session;
      try {
        // Open the new microphone BEFORE touching the current one, so a
        // stale device id leaves the working microphone (and the remembered
        // id) untouched.
        const newStream = await this.getMicStream(deviceId);
        // The call ended (or another began) while the device opened: the
        // new stream belongs to nobody and is released again.
        if (!session || !this.holds(session) || !this.localStream) {
          newStream.getTracks().forEach((track) => track.stop());
          return { ok: false, error: { type: "not_connected" } };
        }

        // Stop VAD before replacing the stream — the cloned monitor track
        // references the old mic and would go stale (deliver silence).
        const vadWasRunning = this.vadInterval !== null;
        this.stopVAD();

        // Stop old tracks
        this.localStream.getTracks().forEach((track) => track.stop());
        this.localStream = newStream;
        session.stream = newStream;
        this.inputDeviceId = deviceId;
        // New tracks start enabled: apply mute/VAD gating before the track
        // reaches the peer, or a muted user would be audible after switching.
        this.updateTrackEnabled();

        // Replace tracks in publisher peer connection
        const sender = this.publisherState.pc
          .getSenders()
          .find((s) => s.track?.kind === "audio");
        if (sender) {
          const newTrack = this.localStream.getAudioTracks()[0];
          await sender.replaceTrack(newTrack);
        }

        // Restart VAD with the new stream's track
        if (vadWasRunning) {
          this.startVAD();
        }

        return { ok: true, value: undefined };
      } catch (err) {
        if (this.isDeviceGoneError(err)) {
          return {
            ok: false,
            error: {
              type: "device_not_found",
              message: err instanceof Error ? err.message : String(err),
            },
          };
        }
        return { ok: false, error: this.mapMediaError(err) };
      }
    }

    // Not in a call: remember it for the next join (which falls back to the
    // default microphone if it is gone by then).
    this.inputDeviceId = deviceId;
    return { ok: true, value: undefined };
  }

  /**
   * Device id the next join (or the running call) uses for the microphone;
   * null = system default. A join resets it to null when the remembered
   * device is gone and it had to fall back to the default.
   */
  getInputDevice(): string | null {
    return this.inputDeviceId;
  }

  /**
   * Route a remote audio element created after {@link setOutputDevice} to
   * the remembered speaker. No-op without a remembered speaker or where
   * setSinkId is unsupported. A speaker that no longer exists is forgotten
   * here (later elements use the default output) and reported as
   * device_not_found; other failures keep the remembered speaker.
   */
  async applyOutputDeviceTo(audio: HTMLAudioElement): Promise<VoiceResult<void>> {
    const deviceId = this.outputDeviceId;
    if (!deviceId || !("setSinkId" in audio)) return { ok: true, value: undefined };
    try {
      await (audio as AudioElementWithSinkId).setSinkId(deviceId);
      return { ok: true, value: undefined };
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      if ((err as { name?: string } | null)?.name === "NotFoundError") {
        console.warn("[BrowserVoiceAdapter] Output device unavailable, using default:", err);
        if (this.outputDeviceId === deviceId) this.outputDeviceId = null;
        return { ok: false, error: { type: "device_not_found", message } };
      }
      console.warn("[BrowserVoiceAdapter] Failed to set sink on element:", err);
      return { ok: false, error: { type: "unknown", message } };
    }
  }

  async setOutputDevice(deviceId: string): Promise<VoiceResult<void>> {
    console.log(`[BrowserVoiceAdapter] Setting output device: ${deviceId}`);

    // Set output device for all remote audio elements
    // Uses setSinkId API (supported in modern browsers)
    try {
      let applied = 0;
      let failed: unknown = null; // transient (e.g. NotAllowedError)
      let notFound: unknown = null; // the speaker no longer exists
      for (const stream of this.remoteStreams.values()) {
        const audioElements = document.querySelectorAll(
          `audio[data-stream-id="${stream.id}"]`,
        );
        for (const audio of audioElements) {
          if ("setSinkId" in audio) {
            try {
              await (audio as AudioElementWithSinkId).setSinkId(deviceId);
              applied++;
            } catch (err) {
              console.warn("[BrowserVoiceAdapter] Failed to set sink on element:", err);
              if ((err as { name?: string } | null)?.name === "NotFoundError") {
                notFound = err;
              } else {
                failed = err;
              }
            }
          }
        }
      }
      // Only a speaker that no longer exists is "not found" (the caller
      // forgets it); other failures must not erase the saved choice.
      if (applied === 0 && notFound) {
        // Gone: keep routing later streams to the previous speaker.
        const message = notFound instanceof Error ? notFound.message : String(notFound);
        return { ok: false, error: { type: "device_not_found", message } };
      }
      // Remember it for remote audio created later (applyOutputDeviceTo);
      // with no streams yet this only records the choice.
      this.outputDeviceId = deviceId;
      if (applied === 0 && failed) {
        const message = failed instanceof Error ? failed.message : String(failed);
        return { ok: false, error: { type: "unknown", message } };
      }
      return { ok: true, value: undefined };
    } catch (err) {
      return {
        ok: false,
        error: {
          type: "device_not_found",
          message: err instanceof Error ? err.message : String(err),
        },
      };
    }
  }

  // Screen sharing

  isScreenSharing(): boolean {
    return this.screenShares.size > 0;
  }

  /**
   * Get information about a specific screen share (or the first one if no streamId).
   * Returns null if not sharing.
   */
  getScreenShareInfo(streamId?: string): { streamId: string; hasAudio: boolean; sourceLabel: string } | null {
    if (this.screenShares.size === 0) {
      return null;
    }

    if (streamId) {
      const entry = this.screenShares.get(streamId);
      if (!entry) return null;

      const videoTrack = entry.stream.getVideoTracks()[0];
      const hasAudio = entry.stream.getAudioTracks().length > 0;
      const sourceLabel = videoTrack?.label || "Screen";

      return { streamId, hasAudio, sourceLabel };
    }

    // No streamId specified — return first entry
    const [firstId, firstEntry] = this.screenShares.entries().next().value!;
    const videoTrack = firstEntry.stream.getVideoTracks()[0];
    const hasAudio = firstEntry.stream.getAudioTracks().length > 0;
    const sourceLabel = videoTrack?.label || "Screen";

    return { streamId: firstId, hasAudio, sourceLabel };
  }

  /**
   * Get the video track for a local screen share.
   */
  getScreenShareTrack(streamId: string): MediaStreamTrack | null {
    const entry = this.screenShares.get(streamId);
    return entry?.stream.getVideoTracks()[0] ?? null;
  }

  /**
   * Get info for all active screen shares.
   */
  getAllScreenShareInfo(): { streamId: string; hasAudio: boolean; sourceLabel: string }[] {
    const result: { streamId: string; hasAudio: boolean; sourceLabel: string }[] = [];
    for (const [id, entry] of this.screenShares) {
      const videoTrack = entry.stream.getVideoTracks()[0];
      const hasAudio = entry.stream.getAudioTracks().length > 0;
      const sourceLabel = videoTrack?.label || "Screen";
      result.push({ streamId: id, hasAudio, sourceLabel });
    }
    return result;
  }

  /**
   * Open the capture (browser picker) for a screen share. Nothing is sent
   * yet: the track is added only by `publishScreenShare` once the server
   * accepted the share (C30). If the capture ends by itself (the browser's
   * own "Stop sharing" bar, the window closes, permission is revoked),
   * `onLocalMediaEnded("screen", id)` asks the owner to run its normal stop.
   */
  async captureScreen(
    options: ScreenShareOptions & { streamId: string },
  ): Promise<VoiceResult<CapturedScreen>> {
    const session = this.session;
    if (!this.publisherState || !session) {
      return { ok: false, error: { type: "not_connected" } };
    }
    const streamId = options.streamId;
    if (this.screenShares.has(streamId)) {
      return { ok: false, error: { type: "unknown", message: "Stream already exists" } };
    }

    let stream: MediaStream;
    try {
      const constraints = this.getDisplayMediaConstraints(options.quality ?? "medium");
      stream = await navigator.mediaDevices.getDisplayMedia({
        video: constraints.video,
        audio: options.withAudio ?? false,
      });
    } catch (err) {
      console.error("[BrowserVoiceAdapter] Failed to capture screen:", err);
      return { ok: false, error: this.mapScreenShareError(err) };
    }
    // The picker can stay open for any length of time: a capture granted
    // after the call ended (or another began) is stopped at once.
    const videoTrack = stream.getVideoTracks()[0];
    if (!this.holds(session) || !videoTrack) {
      stream.getTracks().forEach((track) => track.stop());
      return {
        ok: false,
        error: videoTrack ? { type: "not_connected" } : { type: "not_found", message: "No video" },
      };
    }

    const entry: ScreenShareEntry = { stream, videoSender: null, audioSender: null };
    videoTrack.addEventListener("ended", () => {
      // Only the capture this entry still holds counts.
      if (this.screenShares.get(streamId) !== entry) return;
      this.eventHandlers.onLocalMediaEnded?.("screen", streamId);
    });
    this.screenShares.set(streamId, entry);
    return {
      ok: true,
      value: {
        hasAudio: stream.getAudioTracks().length > 0,
        sourceLabel: videoTrack.label || "Screen",
      },
    };
  }

  /**
   * Add the tracks of a captured screen share to the publisher connection
   * (renegotiation follows through `onnegotiationneeded`).
   */
  async publishScreenShare(streamId: string): Promise<VoiceResult<void>> {
    const publisher = this.publisherState;
    const entry = this.screenShares.get(streamId);
    if (!publisher) return { ok: false, error: { type: "not_connected" } };
    if (!entry) {
      return { ok: false, error: { type: "unknown", message: "No capture for stream" } };
    }
    if (entry.videoSender) return { ok: true, value: undefined };
    const videoTrack = entry.stream.getVideoTracks()[0];
    if (!videoTrack || videoTrack.readyState === "ended") {
      return { ok: false, error: { type: "cancelled", message: "Capture ended" } };
    }
    entry.videoSender = publisher.pc.addTrack(videoTrack, entry.stream);
    const audioTrack = entry.stream.getAudioTracks()[0];
    if (audioTrack) entry.audioSender = publisher.pc.addTrack(audioTrack, entry.stream);
    this.unsentVideos.push({ kind: "screen", streamId });
    return { ok: true, value: undefined };
  }

  /**
   * Stop a screen share, published or only captured: its senders leave the
   * publisher connection (renegotiation follows) and the capture stops.
   */
  async stopScreenShare(streamId?: string): Promise<VoiceResult<void>> {
    const targetId = streamId || this.screenShares.keys().next().value;
    const share = targetId ? this.screenShares.get(targetId) : undefined;
    if (!targetId || !share) {
      return { ok: false, error: { type: "unknown", message: "No such screen share" } };
    }
    this.screenShares.delete(targetId);
    this.forgetSentVideo("screen", targetId);
    const publisher = this.publisherState;
    if (publisher && publisher.pc.signalingState !== "closed") {
      if (share.videoSender) publisher.pc.removeTrack(share.videoSender);
      if (share.audioSender) publisher.pc.removeTrack(share.audioSender);
    }
    share.stream.getTracks().forEach((t) => t.stop());
    return { ok: true, value: undefined };
  }

  async stopAllScreenShares(): Promise<VoiceResult<void>> {
    for (const id of [...this.screenShares.keys()]) {
      await this.stopScreenShare(id);
    }
    return { ok: true, value: undefined };
  }

  // Webcam

  isWebcamActive(): boolean {
    return this.webcamStream !== null;
  }

  /**
   * Open the camera. Nothing is sent until `publishWebcam` (after the
   * server's `webcam_started`, C30). A camera that ends by itself reports
   * `onLocalMediaEnded("webcam", null)`.
   */
  async captureWebcam(options?: WebcamOptions): Promise<VoiceResult<void>> {
    const session = this.session;
    if (!this.publisherState || !session) {
      return { ok: false, error: { type: "not_connected" } };
    }
    if (this.webcamStream) {
      return { ok: false, error: { type: "unknown", message: "Webcam already active" } };
    }
    let stream: MediaStream;
    try {
      stream = await navigator.mediaDevices.getUserMedia({
        video: {
          deviceId: options?.deviceId ? { exact: options.deviceId } : undefined,
          width: { ideal: 640 },
          height: { ideal: 480 },
          frameRate: { ideal: 30 },
        },
      });
    } catch (err) {
      console.error("[BrowserVoiceAdapter] Failed to start webcam:", err);
      return { ok: false, error: this.mapMediaError(err) };
    }
    const videoTrack = stream.getVideoTracks()[0];
    // A camera granted after the call ended (or another began) is stopped.
    if (!this.holds(session) || !videoTrack) {
      stream.getTracks().forEach((track) => track.stop());
      return {
        ok: false,
        error: videoTrack
          ? { type: "not_connected" }
          : { type: "unknown", message: "No video track in webcam stream" },
      };
    }
    videoTrack.addEventListener("ended", () => {
      if (this.webcamStream !== stream) return;
      this.eventHandlers.onLocalMediaEnded?.("webcam", null);
    });
    this.webcamStream = stream;
    this.webcamQuality = options?.quality ?? "medium";
    return { ok: true, value: undefined };
  }

  /** Add the captured camera to the publisher connection (one stream). */
  async publishWebcam(): Promise<VoiceResult<void>> {
    const publisher = this.publisherState;
    const stream = this.webcamStream;
    if (!publisher) return { ok: false, error: { type: "not_connected" } };
    if (!stream) return { ok: false, error: { type: "unknown", message: "Webcam not active" } };
    if (this.webcamSender) return { ok: true, value: undefined };
    const videoTrack = stream.getVideoTracks()[0];
    if (!videoTrack || videoTrack.readyState === "ended") {
      return { ok: false, error: { type: "cancelled", message: "Camera ended" } };
    }
    const transceiver = publisher.pc.addTransceiver(videoTrack, {
      direction: "sendonly",
      streams: [stream],
      sendEncodings: webcamEncodings(QUALITY_BITRATES[this.webcamQuality]),
    });
    this.webcamSender = transceiver.sender;
    this.unsentVideos.push({ kind: "webcam", streamId: null });
    return { ok: true, value: undefined };
  }

  async stopWebcam(): Promise<VoiceResult<void>> {
    if (!this.webcamStream) {
      return { ok: false, error: { type: "unknown", message: "Webcam not active" } };
    }
    this.cleanupWebcamState();
    return { ok: true, value: undefined };
  }

  // Cleanup

  dispose(): void {
    console.log("[BrowserVoiceAdapter] Disposing");
    if (this.session) this.endSession(this.session);
    this.cleanup();
  }

  // Private helper methods

  private async fetchIceConfig(): Promise<RTCConfiguration> {
    const fallback: RTCConfiguration = {
      iceServers: [{ urls: "stun:stun.l.google.com:19302" }],
    };
    try {
      const { getServerUrl, getAccessToken } = await import("@/lib/tauri");
      const serverUrl = getServerUrl();
      const token = getAccessToken();
      if (!token) {
        console.warn("[BrowserVoiceAdapter] No access token, skipping ICE server fetch");
        return fallback;
      }
      const res = await fetch(`${serverUrl}/api/voice/ice-servers`, {
        headers: { Authorization: `Bearer ${token}` },
      });
      if (!res.ok) {
        console.error(
          `[BrowserVoiceAdapter] ICE server fetch failed: HTTP ${res.status}. ` +
          `TURN unavailable — users behind restrictive NATs may not connect.`,
        );
        Sentry.addBreadcrumb({
          category: "voice",
          message: `ICE config fetch failed: ${res.status}`,
          level: "error",
        });
        this.eventHandlers.onWarning?.({
          type: "turn_unavailable",
          message: "TURN server unavailable — voice may not work on restrictive networks",
        });
        return fallback;
      }
      const data = await res.json();
      const iceServers: RTCIceServer[] = (data.ice_servers ?? []).map(
        (s: { urls: string[]; username?: string; credential?: string }) => ({
          urls: s.urls,
          ...(s.username && { username: s.username }),
          ...(s.credential && { credential: s.credential }),
        }),
      );
      if (iceServers.length > 0) {
        const hasTurn = iceServers.some((s) =>
          (Array.isArray(s.urls) ? s.urls : [s.urls]).some((u) => u.startsWith("turn:")),
        );
        console.log(`[BrowserVoiceAdapter] ICE config: ${iceServers.length} servers, TURN=${hasTurn}`);
        return { iceServers };
      }
      return fallback;
    } catch (err) {
      console.error("[BrowserVoiceAdapter] ICE server fetch exception, using fallback STUN", err);
      Sentry.addBreadcrumb({
        category: "voice",
        message: "ICE config fetch exception",
        data: { error: err instanceof Error ? err.message : String(err) },
        level: "error",
      });
      this.eventHandlers.onWarning?.({
        type: "turn_unavailable",
        message: "TURN server unavailable — voice may not work on restrictive networks",
      });
      return fallback;
    }
  }

  /** Report `state` for `session` (ignored once that session has ended). */
  private setState(state: VoiceConnectionState, session: VoiceSessionHandle) {
    if (this.session?.handle.token !== session.token) return;
    this.state = state;
    this.eventHandlers.onStateChange?.(state, session);
  }

  private getDisplayMediaConstraints(
    quality: ScreenShareQuality,
  ): DisplayMediaStreamOptions {
    const qualitySettings = {
      low: { width: 854, height: 480, frameRate: 15 },
      medium: { width: 1280, height: 720, frameRate: 30 },
      high: { width: 1920, height: 1080, frameRate: 30 },
      premium: { width: 1920, height: 1080, frameRate: 60 },
    };

    const settings = qualitySettings[quality];

    return {
      video: {
        cursor: "always",
        width: { ideal: settings.width, max: settings.width },
        height: { ideal: settings.height, max: settings.height },
        frameRate: { ideal: settings.frameRate, max: settings.frameRate },
      } as MediaTrackConstraints,
    };
  }

  /**
   * Map screen share errors to typed VoiceError with actionable messages.
   */
  private mapScreenShareError(err: unknown): VoiceError {
    if (err instanceof DOMException) {
      switch (err.name) {
        case "NotAllowedError":
          // Chrome and Firefox report "Cancel" in their picker as
          // NotAllowedError; only a block by the system or a policy is a
          // real permission problem ("Permission denied by system").
          return /system|policy/i.test(err.message)
            ? { type: "permission_denied", message: err.message }
            : { type: "cancelled", message: "Screen share cancelled" };
        case "AbortError":
          return { type: "cancelled", message: "Screen share cancelled" };
        case "NotFoundError":
          return { type: "not_found", message: "No screen or window found to share" };
        case "NotReadableError":
          return {
            type: "hardware_error",
            message: "Could not access screen. Another app may be blocking screen capture.",
          };
        case "OverconstrainedError":
          return {
            type: "constraint_error",
            message: "Screen share quality settings not supported by your system",
          };
        default:
          return { type: "unknown", message: `Screen share failed: ${err.message}` };
      }
    }

    return {
      type: "unknown",
      message: err instanceof Error ? err.message : "Screen share failed unexpectedly",
    };
  }

  private cleanupWebcamState(): void {
    // Remove track from publisher peer connection
    if (
      this.publisherState &&
      this.webcamSender &&
      this.publisherState.pc.signalingState !== "closed"
    ) {
      this.publisherState.pc.removeTrack(this.webcamSender);
    }

    // Stop the stream tracks
    if (this.webcamStream) {
      this.webcamStream.getTracks().forEach((track) => track.stop());
    }

    // Clear state
    this.webcamStream = null;
    this.webcamSender = null;
    this.forgetSentVideo("webcam", null);
  }

  private setupPublisherPC(session: BrowserSession) {
    const publisher = session.publisher;
    if (!publisher) return;
    const channelId = session.handle.channelId;

    // Client-initiated negotiation: create offer and send to server
    // Uses a negotiation lock to prevent concurrent offers when multiple
    // tracks are added in quick succession (e.g., mic + screen share).
    publisher.pc.onnegotiationneeded = async () => {
      const current = this.publisherState;
      if (!current || session.ended) return;
      // Given up (reported lost): nothing more is offered on this session.
      if (session.givenUp) return;

      if (this.isNegotiating) {
        this.pendingNegotiation = true;
        return;
      }

      this.isNegotiating = true;
      try {
        const offer = await current.pc.createOffer();
        await current.pc.setLocalDescription(offer);
        // What this offer carries (ended if its answer is refused).
        this.videosInOffer.push(...this.unsentVideos.splice(0));
        this.armOfferDeadline(current, session);

        const { wsSend } = await import("@/lib/tauri");
        await wsSend({
          type: "voice_publisher_offer",
          channel_id: channelId,
          sdp: offer.sdp!,
        });
      } catch (err) {
        console.error("[BrowserVoiceAdapter] Publisher negotiation failed:", err);
        // A negotiation of an ended session changes nothing of the current one.
        if (!this.holds(session) || this.publisherState !== current) return;
        if (current.pc.signalingState === "have-local-offer") {
          // Set locally but not sent: withdrawn like an offer whose answer was refused.
          await this.offerFailed(current, session, false);
        } else {
          this.clearOfferDeadline(session);
          this.isNegotiating = false;
        }
      }
    };

    // ICE candidate handler for publisher
    publisher.pc.onicecandidate = (event) => {
      if (event.candidate) {
        const candidateJson = JSON.stringify(event.candidate.toJSON());
        // Send ICE candidate with pc_type via WS
        import("@/lib/tauri")
          .then(({ wsSend }) =>
            wsSend({
              type: "voice_ice_candidate",
              channel_id: channelId,
              candidate: candidateJson,
              pc_type: "publisher",
            })
          )
          .catch((err) => {
            console.error("[BrowserVoiceAdapter] Failed to send publisher ICE candidate:", err);
          });
      }
    };

    // Connection state change — publisher PC determines connected state
    publisher.pc.onconnectionstatechange = () => {
      // A connection of an ended session has nothing to report any more.
      if (session.ended) return;
      const state = publisher.pc.connectionState;
      console.log(`[BrowserVoiceAdapter] Publisher connection state: ${state}`);

      const next = mapPublisherState(state);
      this.setState(next.state, session.handle);
      if (state === "connected") {
        const elapsed = Date.now() - this.joinStartTime;
        Sentry.addBreadcrumb({ category: "voice", message: "voice_connected", data: { channel_id: this.channelId ?? "", duration_ms: elapsed }, level: "info" });
        // After a short ICE outage the VAD is still running.
        if (this.vadInterval === null) this.startVAD();
      }
      if (next.lost) {
        this.eventHandlers.onError?.(
          {
            type: "connection_failed",
            reason: "Publisher peer connection failed",
            retriable: true,
          },
          session.handle,
        );
        this.eventHandlers.onConnectionLost?.(session.handle);
      }
    };
  }

  private setupSubscriberPC(session: BrowserSession) {
    const subscriber = session.subscriber;
    if (!subscriber) return;
    const channelId = session.handle.channelId;

    // Remote track handler — all remote tracks arrive on subscriberPC
    subscriber.pc.ontrack = (event) => {
      if (session.ended) return;
      const track = event.track;
      const stream = event.streams[0];

      if (!stream) {
        console.warn(`[BrowserVoiceAdapter] Remote ${track.kind} track received WITHOUT stream association — cannot identify source`);
        return;
      }

      // Parse stream ID format: "{userId}:{sourceType}" using Display format
      // (e.g. "uuid:webcam", "uuid:screen_video:stream_uuid", "uuid:microphone")
      // Split on first colon only to get [userId, sourceType]
      const colonIdx = stream.id.indexOf(":");
      const userId = colonIdx > 0 ? stream.id.slice(0, colonIdx) : stream.id;
      const sourceType = colonIdx > 0 ? stream.id.slice(colonIdx + 1) : "";

      console.log(
        `[BrowserVoiceAdapter] Remote ${track.kind} track received on subscriberPC, source: ${sourceType}, from: ${userId}, streamId: ${stream.id}`,
      );

      if (track.kind === "video") {
        if (sourceType === "webcam") {
          // Webcam video track
          console.log("[BrowserVoiceAdapter] Webcam video track from:", userId);
          this.eventHandlers.onWebcamTrack?.(userId, track);

          track.onended = () => {
            console.log(
              "[BrowserVoiceAdapter] Webcam track ended for:",
              userId,
            );
            this.eventHandlers.onWebcamTrackRemoved?.(userId);
          };
        } else {
          // Screen share video track — parse stream_id from "screen_video:uuid"
          const streamId = this.parseScreenShareStreamId(sourceType);
          console.log(
            "[BrowserVoiceAdapter] Screen share video track from:",
            userId,
            "streamId:",
            streamId,
          );
          this.eventHandlers.onScreenShareTrack?.(userId, streamId, track);

          track.onended = () => {
            console.log("[BrowserVoiceAdapter] Screen share track ended, streamId:", streamId);
            this.eventHandlers.onScreenShareTrackRemoved?.(userId, streamId);
          };
        }
      } else {
        // Audio track = voice (Microphone) or screen audio (ScreenAudio).
        // It plays from a stream of its own that holds exactly this track:
        // the event's stream object can hold another track of the same
        // person for a moment (for example while they switch devices).
        const played = new MediaStream([track]);
        this.remoteStreams.set(userId, played);
        // Tracks that arrive while deafened (e.g. after a rejoin) stay silent.
        track.enabled = !this.deafened;

        const remoteTrack: RemoteTrack = {
          trackId: track.id,
          userId,
          stream: played,
          muted: false,
        };

        this.eventHandlers.onRemoteTrack?.(remoteTrack, session.handle);

        track.onended = () => {
          console.log("[BrowserVoiceAdapter] Remote audio track ended");
          // A newer track of this person plays now: it stays.
          if (this.remoteStreams.get(userId) !== played) return;
          this.remoteStreams.delete(userId);
          this.eventHandlers.onRemoteTrackRemoved?.(userId);
        };
      }
    };

    // ICE candidate handler for subscriber
    subscriber.pc.onicecandidate = (event) => {
      if (event.candidate) {
        const candidateJson = JSON.stringify(event.candidate.toJSON());
        import("@/lib/tauri")
          .then(({ wsSend }) =>
            wsSend({
              type: "voice_ice_candidate",
              channel_id: channelId,
              candidate: candidateJson,
              pc_type: "subscriber",
            })
          )
          .catch((err) => {
            console.error("[BrowserVoiceAdapter] Failed to send subscriber ICE candidate:", err);
          });
      }
    };

    // Subscriber connection state (log only, publisher determines main state)
    subscriber.pc.onconnectionstatechange = () => {
      if (session.ended) return;
      const state = subscriber.pc.connectionState;
      console.log(`[BrowserVoiceAdapter] Subscriber connection state: ${state}`);

      if (state === "failed") {
        this.eventHandlers.onError?.(
          {
            type: "connection_failed",
            reason: "Subscriber connection failed — you may not hear other participants",
            retriable: true,
          },
          session.handle,
        );
      }
    };
  }

  private startVAD() {
    if (!this.localStream) return;

    console.log("[BrowserVoiceAdapter] Starting VAD monitoring");

    try {
      // Clone the mic track for VAD analysis. The clone must be explicitly
      // enabled because cloned tracks inherit the original's enabled state
      // (W3C MediaStreamTrack spec). When VAD gating has disabled the
      // original track, the clone would otherwise produce silence too.
      const srcTrack = this.localStream.getAudioTracks()[0];
      if (!srcTrack) return;
      this.vadMonitorTrack = srcTrack.clone();
      this.vadMonitorTrack.enabled = true;
      const vadStream = new MediaStream([this.vadMonitorTrack]);

      this.vadAudioContext = new AudioContext();
      const source = this.vadAudioContext.createMediaStreamSource(vadStream);
      this.vadAnalyser = this.vadAudioContext.createAnalyser();
      this.vadAnalyser.fftSize = 256;
      source.connect(this.vadAnalyser);

      // Monitor audio level every 75ms (balances gating responsiveness vs CPU)
      this.vadInterval = window.setInterval(() => {
        if (!this.vadAnalyser || this.muted) {
          // Don't trigger speaking when muted
          if (this.vadSpeaking) {
            this.vadSpeaking = false;
            this.clearVadHold();
          }
          this.eventHandlers.onSpeakingChange?.(false);
          return;
        }

        const dataArray = new Uint8Array(this.vadAnalyser.frequencyBinCount);
        this.vadAnalyser.getByteFrequencyData(dataArray);

        // Calculate RMS volume
        const sum = dataArray.reduce((acc, val) => acc + val, 0);
        const average = sum / dataArray.length;

        // Normalize to 0-100
        const level = Math.min(100, Math.round((average / 255) * 100 * 2));

        // Threshold: user setting (0.0–1.0) mapped to 0–100 scale
        const threshold = this.vadThreshold * 100;
        const isSpeaking = level > threshold;

        // VAD gating: actually mute/unmute the audio track
        if (this.vadEnabled) {
          if (isSpeaking) {
            // Speech detected — open gate immediately
            this.clearVadHold();
            if (!this.vadSpeaking) {
              this.vadSpeaking = true;
              this.updateTrackEnabled();
            }
          } else if (this.vadSpeaking && !this.vadHoldTimeout) {
            // Speech stopped — start hold timer before closing gate
            this.vadHoldTimeout = window.setTimeout(() => {
              this.vadHoldTimeout = null;
              this.vadSpeaking = false;
              this.updateTrackEnabled();
              this.eventHandlers.onSpeakingChange?.(false);
            }, BrowserVoiceAdapter.VAD_HOLD_MS);
          }
        }

        // Speaking indicator: use gating state when VAD is active so the
        // UI stays in sync with what's actually being transmitted.
        const speaking = this.vadEnabled ? this.vadSpeaking : isSpeaking;
        this.eventHandlers.onSpeakingChange?.(speaking);
      }, 75);
    } catch (err) {
      console.error("[BrowserVoiceAdapter] Failed to start VAD:", err);
    }
  }

  private clearVadHold(): void {
    if (this.vadHoldTimeout) {
      clearTimeout(this.vadHoldTimeout);
      this.vadHoldTimeout = null;
    }
  }

  private stopVAD() {
    console.log("[BrowserVoiceAdapter] Stopping VAD monitoring");

    if (this.vadInterval) {
      clearInterval(this.vadInterval);
      this.vadInterval = null;
    }

    this.clearVadHold();
    this.vadSpeaking = false;

    if (this.vadMonitorTrack) {
      this.vadMonitorTrack.stop();
      this.vadMonitorTrack = null;
    }

    if (this.vadAudioContext) {
      this.vadAudioContext.close();
      this.vadAudioContext = null;
    }

    this.vadAnalyser = null;
  }

  private cleanup() {
    // Stop VAD
    this.stopVAD();

    // Stop all screen shares (stop media tracks before closing peer connections)
    for (const entry of this.screenShares.values()) {
      entry.stream.getTracks().forEach((track) => track.stop());
    }
    this.screenShares.clear();

    // Stop local stream
    if (this.localStream) {
      this.localStream.getTracks().forEach((track) => track.stop());
      this.localStream = null;
    }

    // Close both peer connections (also drops buffered ICE candidates)
    if (this.publisherState) {
      this.publisherState.pc.close();
      this.publisherState = null;
    }
    if (this.subscriberState) {
      this.subscriberState.pc.close();
      this.subscriberState = null;
    }

    // Clear remote streams
    this.remoteStreams.clear();

    // Reset negotiation lock
    this.isNegotiating = false;
    this.pendingNegotiation = false;
    this.unsentVideos = [];
    this.videosInOffer = [];

    // Stop mic test if running
    this.stopMicTest();
  }

  /**
   * Parse stream_id from a TrackSource Display string like "screen_video:uuid".
   * Falls back to "unknown" if the format doesn't match.
   */
  private parseScreenShareStreamId(sourceType: string): string {
    // Format: "screen_video:01234567-89ab-cdef-0123-456789abcdef"
    const match = sourceType.match(/^screen_(?:video|audio):(.+)$/);
    return match?.[1] ?? "unknown";
  }

  private mapMediaError(err: unknown): VoiceError {
    if (err instanceof DOMException) {
      switch (err.name) {
        case "NotAllowedError":
        case "PermissionDeniedError":
          return {
            type: "permission_denied",
            message:
              "Microphone access denied. Please allow microphone in browser settings.",
          };
        case "NotFoundError":
        case "DevicesNotFoundError":
          return {
            type: "device_not_found",
            message: "No microphone found. Please connect a microphone.",
          };
        case "NotReadableError":
        case "TrackStartError":
          return {
            type: "device_in_use",
            message: "Microphone is being used by another app.",
          };
        default:
          return {
            type: "unknown",
            message: err.message || "An unknown error occurred",
          };
      }
    }

    return {
      type: "unknown",
      message: err instanceof Error ? err.message : String(err),
    };
  }
}
