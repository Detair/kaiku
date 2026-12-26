/**
 * Tauri Voice Adapter
 *
 * Wrapper that delegates to Tauri commands (native Rust implementation)
 */

import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  AudioStreamError,
  VoiceAdapter,
  VoiceConnectionState,
  VoiceError,
  CapturedScreen,
  VoiceResult,
  VoiceAdapterEvents,
  AudioDevice,
  AudioDeviceList,
  ScreenShareOptions,
  WebcamOptions,
  ConnectionMetrics,
  CaptureSource,
  RawConnectionStats,
} from "./types";
import { buildConnectionMetrics, deltaLossPercent } from "./types";
import {
  isNativeJoinCancelled,
  VOICE_JOIN_CANCELLED,
  type VoiceSessionHandle,
} from "./voiceSession";

import * as Sentry from "@sentry/browser";

/** Audio device as returned by the `get_audio_devices` command. */
interface NativeAudioDevice {
  /** Stable device id (CPAL device id); pass back to the device commands. */
  device_id: string;
  label: string;
  is_default: boolean;
  /** `false` for ALSA PCMs hidden from the curated list. */
  curated: boolean;
  /** Name older versions stored as the selection (device description). */
  legacy_name?: string;
}

interface NativeAudioDeviceList {
  inputs: NativeAudioDevice[];
  outputs: NativeAudioDevice[];
}

/** Payload of the native `voice:session_state` event (wire format). */
interface NativeSessionState {
  /** Native epoch of the session the state belongs to. */
  epoch: number | null;
  /** Rust `ConnectionState` name. */
  state: string;
}

/**
 * One voice session of the adapter and the epoch the native process gave
 * it. Native ends a session only when told its epoch.
 */
interface NativeSession {
  readonly handle: VoiceSessionHandle;
  /** Null until `begin_voice_session` answered. */
  nativeEpoch: number | null;
  /** Ended: a join step that resumes now stops. */
  ended: boolean;
}

/**
 * Error of a native capture command. Codes from Rust: `PORTAL_CANCELLED`
 * (the system dialog was closed), `PORTAL_UNAVAILABLE` (no portal on this
 * Linux system), `PERMISSION_DENIED` (macOS screen recording not allowed).
 */
export function mapCaptureError(err: unknown): VoiceError {
  const text = typeof err === "string" ? err : err instanceof Error ? err.message : String(err);
  if (text.startsWith("PORTAL_CANCELLED")) return { type: "cancelled", message: "portal" };
  if (text.startsWith("PORTAL_UNAVAILABLE")) return { type: "not_found", message: "portal_unavailable" };
  if (text.startsWith("PORTAL_DENIED")) return { type: "permission_denied", message: "portal_denied" };
  if (text.startsWith("PERMISSION_DENIED")) return { type: "permission_denied", message: text };
  if (text.startsWith("NO_DEVICE")) return { type: "device_not_found", message: text };
  if (/not connected|Not in a voice channel|Voice not initialized/i.test(text)) {
    return { type: "not_connected" };
  }
  return { type: "unknown", message: text };
}

/**
 * Adapter state for a native publisher state (Rust `ConnectionState`,
 * payload of `voice:session_state`). `Reconnecting` is a short ICE outage (A8); `Failed`
 * also shows reconnecting and sets `lost` so the store rejoins (C32).
 */
export function mapNativeVoiceState(payload: string): {
  state: VoiceConnectionState;
  lost: boolean;
} {
  switch (payload) {
    case "Connected":
      return { state: "connected", lost: false };
    case "Connecting":
      return { state: "connecting", lost: false };
    case "Reconnecting":
      return { state: "reconnecting", lost: false };
    case "Failed":
      return { state: "reconnecting", lost: true };
    default:
      return { state: "disconnected", lost: false };
  }
}

export class TauriVoiceAdapter implements VoiceAdapter {
  private state: VoiceConnectionState = "disconnected";
  private channelId: string | null = null;
  /** The open session (its join may still be running). */
  private session: NativeSession | null = null;
  /**
   * Sessions by native epoch whose `voice_join` was not reported as sent
   * yet, open or ended: native may have sent it right before the end.
   */
  private readonly unsentJoins = new Map<number, VoiceSessionHandle>();
  private muted = false;
  private deafened = false;
  private noiseSuppression = false;
  private webcamActive = false;
  /** Native publication id of the prepared or running camera. */
  private webcamId: string | null = null;

  // Previous cumulative receive counters for interval packet-loss
  // calculation (same pattern as the browser adapter's prevStats)
  private prevStats: { lost: number; received: number } | null = null;

  // Screen share state (native Rust capture) — multi-stream
  private activeScreenShares: Map<
    string,
    { sourceName: string; withAudio: boolean }
  > = new Map();

  // Event handlers
  private eventHandlers: Partial<VoiceAdapterEvents> = {};
  private unlisteners: UnlistenFn[] = [];
  /** Set by dispose(); registrations that finish afterwards are released. */
  private disposed = false;

  constructor() {
    console.log("[TauriVoiceAdapter] Initialized");
    this.setupEventListeners().catch((err) =>
      console.error("[TauriVoiceAdapter] Failed to register voice listeners:", err),
    );
  }

  // Lifecycle methods

  async join(handle: VoiceSessionHandle): Promise<VoiceResult<VoiceSessionHandle>> {
    const channelId = handle.channelId;
    console.log(`[TauriVoiceAdapter] Joining channel: ${channelId}`);
    const cancelled = (): VoiceResult<VoiceSessionHandle> => ({
      ok: false,
      error: { ...VOICE_JOIN_CANCELLED },
    });

    // A session of this window that is still open ends first, by its own
    // handle and native epoch, without a message to the server.
    while (this.session) await this.end(this.session.handle, false);

    const session: NativeSession = { handle, nativeEpoch: null, ended: false };
    this.session = session;
    try {
      // The native process allocates the session epoch (one order across
      // reloads and windows); `join_voice` checks it after every await and
      // before each message, and the leave of this session names it.
      const nativeEpoch = await invoke<number>("begin_voice_session");
      // Ended before native knew the epoch: nothing native exists for it.
      if (session.ended) return cancelled();
      session.nativeEpoch = nativeEpoch;
      this.unsentJoins.set(nativeEpoch, handle);
      await invoke("join_voice", { channelId, epoch: nativeEpoch });
      // Ended after native finished: the leave that ended it named this
      // epoch and runs after this join on the native side.
      if (session.ended) return cancelled();
      this.channelId = channelId;
      this.setState("connecting", handle);
      return { ok: true, value: handle };
    } catch (err) {
      if (session.ended) return cancelled();
      // The join failed: its session ends here, including whatever native
      // set up before the error. Native tells the server only if it had
      // got as far as entering the channel.
      await this.end(handle, true);
      if (isNativeJoinCancelled(err)) {
        // Native cancelled a join this window still wants (e.g. a leave in
        // another window): a failure the user sees, not a silent cancel.
        return {
          ok: false,
          error: { type: "connection_failed", reason: "voice session ended", retriable: true },
        };
      }
      return { ok: false, error: this.mapTauriError(err) };
    }
  }

  async leave(handle: VoiceSessionHandle): Promise<VoiceResult<void>> {
    console.log("[TauriVoiceAdapter] Leaving voice");
    return this.end(handle, true);
  }

  async teardown(handle: VoiceSessionHandle): Promise<VoiceResult<void>> {
    console.log("[TauriVoiceAdapter] Tearing down voice without signalling");
    return this.end(handle, false);
  }

  async probePublisher(handle: VoiceSessionHandle): Promise<boolean> {
    const session = this.session;
    if (!session || session.ended || session.handle.token !== handle.token) return false;
    if (session.nativeEpoch === null) return false;
    try {
      // Native reads the peer connection's own state for this epoch.
      return await invoke<boolean>("voice_probe", { epoch: session.nativeEpoch });
    } catch (err) {
      console.warn("[TauriVoiceAdapter] Probing the voice connection failed:", err);
      return false;
    }
  }

  /**
   * End the session `handle` names: local state at once, then the native
   * session by its epoch (native leaves a newer session alone). `notify`
   * sends `VoiceLeave`. A session this adapter no longer has is a no-op.
   */
  private async end(handle: VoiceSessionHandle, notify: boolean): Promise<VoiceResult<void>> {
    const session = this.session;
    if (!session || session.ended || session.handle.token !== handle.token) {
      return { ok: true, value: undefined };
    }
    session.ended = true;
    this.session = null;
    this.channelId = null;
    this.prevStats = null;
    // Native leave_voice also stops every share and the webcam.
    this.activeScreenShares.clear();
    this.webcamActive = false;
    this.state = "disconnected";
    this.eventHandlers.onStateChange?.("disconnected", handle);

    // Native never heard of a session whose epoch was still being allocated.
    if (session.nativeEpoch === null) return { ok: true, value: undefined };
    try {
      await invoke("leave_voice", { silent: !notify, epoch: session.nativeEpoch });
      return { ok: true, value: undefined };
    } catch (err) {
      return { ok: false, error: this.mapTauriError(err) };
    }
  }

  // Audio control

  async setMute(muted: boolean): Promise<VoiceResult<void>> {
    console.log(`[TauriVoiceAdapter] Set mute: ${muted}`);

    try {
      await invoke("set_mute", { muted });
      this.muted = muted;
      this.eventHandlers.onLocalMuteChange?.(muted);
      return { ok: true, value: undefined };
    } catch (err) {
      return { ok: false, error: this.mapTauriError(err) };
    }
  }

  async setDeafen(deafened: boolean): Promise<VoiceResult<void>> {
    console.log(`[TauriVoiceAdapter] Set deafen: ${deafened}`);

    try {
      await invoke("set_deafen", { deafened });
      this.deafened = deafened;

      // Also mute when deafened
      if (deafened && !this.muted) {
        await this.setMute(true);
      }

      return { ok: true, value: undefined };
    } catch (err) {
      return { ok: false, error: this.mapTauriError(err) };
    }
  }

  async setNoiseSuppression(enabled: boolean): Promise<VoiceResult<void>> {
    console.log(`[TauriVoiceAdapter] Set noise suppression: ${enabled}`);

    try {
      await invoke("set_noise_suppression", { enabled });
      this.noiseSuppression = enabled;
      return { ok: true, value: undefined };
    } catch (err) {
      console.error("[TauriVoiceAdapter] Failed to set noise suppression:", err);
      return { ok: false, error: { type: "unknown", message: String(err) } };
    }
  }

  setVadConfig(enabled: boolean, threshold: number): void {
    invoke("set_vad_config", { enabled, threshold }).catch((err) =>
      console.error("[TauriVoiceAdapter] Failed to set VAD config:", err),
    );
  }

  // Signaling — dual PeerConnection model
  // Note: Tauri backend handles WebRTC internally; these are thin wrappers

  async handlePublisherAnswer(
    channelId: string,
    sdp: string,
  ): Promise<VoiceResult<void>> {
    console.log(`[TauriVoiceAdapter] Handling publisher answer for channel: ${channelId}`);

    try {
      await invoke("handle_voice_publisher_answer", { channelId, sdp });
      return { ok: true, value: undefined };
    } catch (err) {
      return { ok: false, error: this.mapTauriError(err) };
    }
  }

  async handleSubscriberOffer(
    channelId: string,
    sdp: string,
  ): Promise<VoiceResult<string>> {
    console.log(`[TauriVoiceAdapter] Handling subscriber offer for channel: ${channelId}`);

    try {
      const answer = await invoke<string>("handle_voice_subscriber_offer", { channelId, sdp });
      return { ok: true, value: answer };
    } catch (err) {
      return { ok: false, error: this.mapTauriError(err) };
    }
  }

  async handleIceCandidate(
    channelId: string,
    candidate: string,
    pcType: string = "publisher",
  ): Promise<VoiceResult<void>> {
    const startTime = performance.now();

    try {
      await invoke("handle_voice_ice_candidate", { channelId, candidate, pcType });

      const elapsed = performance.now() - startTime;
      console.log(
        `[TauriVoiceAdapter] ICE candidate processed (${elapsed.toFixed(2)}ms)`,
      );

      return { ok: true, value: undefined };
    } catch (err) {
      const elapsed = performance.now() - startTime;
      console.error(
        `[TauriVoiceAdapter] ICE candidate failed after ${elapsed.toFixed(2)}ms:`,
        err,
      );

      return { ok: false, error: this.mapTauriError(err) };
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
    try {
      const raw = await invoke<RawConnectionStats | null>(
        "voice_connection_stats",
      );
      if (!raw) {
        this.prevStats = null;
        return null;
      }
      // Nothing measured yet (no RTCP receiver report, no inbound audio):
      // stay in the "unknown" state instead of fabricating 0ms / good.
      if (raw.rtt_ms === null && raw.packets_received === 0) {
        this.prevStats = null;
        return null;
      }

      const packetLoss = deltaLossPercent(
        this.prevStats,
        raw.packets_lost,
        raw.packets_received,
      );
      this.prevStats = {
        lost: raw.packets_lost,
        received: raw.packets_received,
      };

      return buildConnectionMetrics(
        raw.rtt_ms ?? 0,
        packetLoss,
        raw.jitter_ms ?? 0,
        Date.now(),
      );
    } catch (err) {
      console.warn("[TauriVoiceAdapter] Failed to fetch native stats:", err);
      return null;
    }
  }

  setEventHandlers(handlers: Partial<VoiceAdapterEvents>): void {
    this.eventHandlers = { ...this.eventHandlers, ...handlers };
  }

  // Microphone test

  async startMicTest(deviceId?: string): Promise<VoiceResult<void>> {
    console.log("[TauriVoiceAdapter] Starting mic test");

    try {
      await invoke("start_mic_test", { deviceId: deviceId || null });
      return { ok: true, value: undefined };
    } catch (err) {
      return { ok: false, error: this.mapTauriError(err) };
    }
  }

  async stopMicTest(): Promise<VoiceResult<void>> {
    console.log("[TauriVoiceAdapter] Stopping mic test");

    try {
      await invoke("stop_mic_test");
      return { ok: true, value: undefined };
    } catch (err) {
      return { ok: false, error: this.mapTauriError(err) };
    }
  }

  getMicTestLevel(): number {
    // Synchronous call not supported in Tauri, need to poll
    // This should be called periodically from the UI
    return 0; // Will be updated by event
  }

  // Device enumeration

  async getAudioDevices(): Promise<VoiceResult<AudioDeviceList>> {
    try {
      // The native list uses the snake_case wire format; map it to the
      // shared AudioDevice shape (same as the browser adapter's).
      const devices = await invoke<NativeAudioDeviceList>("get_audio_devices");
      const toDevice = (d: NativeAudioDevice): AudioDevice => ({
        deviceId: d.device_id,
        label: d.label,
        isDefault: d.is_default,
        curated: d.curated,
        ...(d.legacy_name ? { legacyName: d.legacy_name } : {}),
      });
      return {
        ok: true,
        value: {
          inputs: devices.inputs.map(toDevice),
          outputs: devices.outputs.map(toDevice),
        },
      };
    } catch (err) {
      return { ok: false, error: this.mapTauriError(err) };
    }
  }

  async setInputDevice(deviceId: string): Promise<VoiceResult<void>> {
    console.log(`[TauriVoiceAdapter] Setting input device: ${deviceId}`);

    try {
      await invoke("set_input_device", { deviceId });
      return { ok: true, value: undefined };
    } catch (err) {
      return { ok: false, error: this.mapTauriError(err) };
    }
  }

  async setUserVolume(userId: string, volume: number): Promise<VoiceResult<void>> {
    try {
      await invoke("set_user_volume", { userId, volume });
      return { ok: true, value: undefined };
    } catch (err) {
      return { ok: false, error: this.mapTauriError(err) };
    }
  }

  async setOutputDevice(deviceId: string): Promise<VoiceResult<void>> {
    console.log(`[TauriVoiceAdapter] Setting output device: ${deviceId}`);

    try {
      await invoke("set_output_device", { deviceId });
      return { ok: true, value: undefined };
    } catch (err) {
      return { ok: false, error: this.mapTauriError(err) };
    }
  }

  // Screen sharing (native Rust capture via Tauri commands)

  isScreenSharing(): boolean {
    return this.activeScreenShares.size > 0;
  }

  /**
   * Get information about a screen share by stream ID.
   * Returns null if not sharing or stream not found.
   */
  getScreenShareInfo(streamId?: string): { streamId: string; hasAudio: boolean; sourceLabel: string } | null {
    if (this.activeScreenShares.size === 0) {
      return null;
    }

    if (streamId) {
      const info = this.activeScreenShares.get(streamId);
      if (!info) return null;
      return {
        streamId,
        hasAudio: info.withAudio,
        sourceLabel: info.sourceName,
      };
    }

    // Return first share if no streamId specified
    const [firstId, firstInfo] = [...this.activeScreenShares.entries()][0];
    return {
      streamId: firstId,
      hasAudio: firstInfo.withAudio,
      sourceLabel: firstInfo.sourceName,
    };
  }

  /**
   * Get info for all active screen shares.
   */
  getAllScreenShareInfo(): { streamId: string; hasAudio: boolean; sourceLabel: string }[] {
    return [...this.activeScreenShares.entries()].map(([id, info]) => ({
      streamId: id,
      hasAudio: info.withAudio,
      sourceLabel: info.sourceName,
    }));
  }

  /**
   * Get the video track for a local screen share.
   * Tauri uses native capture — no MediaStreamTrack available.
   */
  getScreenShareTrack(_streamId: string): MediaStreamTrack | null {
    return null;
  }

  /**
   * Enumerate native capture sources (monitors and windows).
   */
  async enumerateCaptureSources(): Promise<CaptureSource[] | null> {
    try {
      return await invoke<CaptureSource[]>("enumerate_capture_sources");
    } catch (err) {
      console.error(
        "[TauriVoiceAdapter] Failed to enumerate capture sources:",
        err,
      );
      return null;
    }
  }

  /**
   * Prepare a native capture: check the source (Windows/macOS) or let the
   * system dialog choose it (Linux portal). Nothing is sent yet; the track
   * is added by `publishScreenShare` after the server accepted the share.
   */
  async captureScreen(
    options: ScreenShareOptions & { streamId: string },
  ): Promise<VoiceResult<CapturedScreen>> {
    if (this.activeScreenShares.size > 0) {
      return { ok: false, error: { type: "unknown", message: "Already sharing" } };
    }
    try {
      const prepared = await invoke<{ source_name: string; has_audio: boolean }>(
        "prepare_screen_share",
        {
          streamId: options.streamId,
          sourceId: options.sourceId ?? null,
          quality: options.quality ?? "medium",
          withAudio: options.withAudio ?? false,
        },
      );
      this.activeScreenShares.set(options.streamId, {
        sourceName: prepared.source_name,
        withAudio: prepared.has_audio,
      });
      return {
        ok: true,
        value: { hasAudio: prepared.has_audio, sourceLabel: prepared.source_name || "Screen" },
      };
    } catch (err) {
      console.error("[TauriVoiceAdapter] Failed to prepare screen share:", err);
      return { ok: false, error: mapCaptureError(err) };
    }
  }

  /** Start the prepared capture and send it (track added, renegotiated). */
  async publishScreenShare(streamId: string): Promise<VoiceResult<void>> {
    if (!this.activeScreenShares.has(streamId)) {
      return { ok: false, error: { type: "unknown", message: "No capture for stream" } };
    }
    try {
      await invoke("start_screen_share", { streamId });
      return { ok: true, value: undefined };
    } catch (err) {
      console.error("[TauriVoiceAdapter] Failed to start screen share:", err);
      return { ok: false, error: mapCaptureError(err) };
    }
  }

  async stopScreenShare(streamId?: string): Promise<VoiceResult<void>> {
    const targetId = streamId ?? [...this.activeScreenShares.keys()][0];
    if (!targetId) {
      return { ok: false, error: { type: "unknown", message: "Not sharing screen" } };
    }
    // Forgotten first: a stop that fails natively still ends the share here.
    this.activeScreenShares.delete(targetId);
    try {
      await invoke("stop_screen_share", { streamId: targetId });
      return { ok: true, value: undefined };
    } catch (err) {
      console.error("[TauriVoiceAdapter] Failed to stop screen share:", err);
      return { ok: false, error: this.mapTauriError(err) };
    }
  }

  async stopAllScreenShares(): Promise<VoiceResult<void>> {
    const streamIds = [...this.activeScreenShares.keys()];
    for (const streamId of streamIds) {
      try {
        await invoke("stop_screen_share", { streamId });
      } catch (err) {
        console.error(`[TauriVoiceAdapter] Failed to stop screen share ${streamId}:`, err);
      }
    }
    this.activeScreenShares.clear();
    return { ok: true, value: undefined };
  }

  // Webcam (delegates to Tauri Rust backend)

  isWebcamActive(): boolean {
    return this.webcamActive;
  }

  /** Check the camera and remember the choice; nothing is sent yet. */
  async captureWebcam(options?: WebcamOptions): Promise<VoiceResult<void>> {
    if (this.webcamActive) {
      return { ok: false, error: { type: "unknown", message: "Webcam already active" } };
    }
    try {
      this.webcamId = await invoke<string>("prepare_webcam", {
        quality: options?.quality ?? "medium",
        deviceId: options?.deviceId != null ? Number(options.deviceId) : null,
      });
      this.webcamActive = true;
      return { ok: true, value: undefined };
    } catch (err) {
      console.error("[TauriVoiceAdapter] Failed to prepare webcam:", err);
      return { ok: false, error: mapCaptureError(err) };
    }
  }

  /** Start the prepared camera and send it (after `webcam_started`). */
  async publishWebcam(): Promise<VoiceResult<void>> {
    if (!this.webcamActive) {
      return { ok: false, error: { type: "unknown", message: "Webcam not active" } };
    }
    try {
      await invoke("start_webcam", { publicationId: this.webcamId });
      return { ok: true, value: undefined };
    } catch (err) {
      console.error("[TauriVoiceAdapter] Failed to start webcam:", err);
      return { ok: false, error: mapCaptureError(err) };
    }
  }

  async stopWebcam(): Promise<VoiceResult<void>> {
    console.log("[TauriVoiceAdapter] Stopping webcam");

    if (!this.webcamActive) {
      return {
        ok: false,
        error: { type: "unknown", message: "Webcam not active" },
      };
    }

    const publicationId = this.webcamId;
    this.webcamActive = false;
    this.webcamId = null;
    try {
      // Names this camera: a late stop never ends a newer one.
      await invoke("stop_webcam", { publicationId });
      console.log("[TauriVoiceAdapter] Webcam stopped");
      return { ok: true, value: undefined };
    } catch (err) {
      console.error("[TauriVoiceAdapter] Failed to stop webcam:", err);
      return { ok: false, error: this.mapTauriError(err) };
    }
  }

  // Cleanup

  dispose(): void {
    console.log("[TauriVoiceAdapter] Disposing");

    // Clean up webcam if active (fire-and-forget)
    if (this.webcamActive) {
      invoke("stop_webcam", { publicationId: this.webcamId }).catch(() => {});
      this.webcamActive = false;
      this.webcamId = null;
    }

    // Clean up all screen shares (fire-and-forget)
    for (const streamId of this.activeScreenShares.keys()) {
      invoke("stop_screen_share", { streamId }).catch(() => {});
    }
    this.activeScreenShares.clear();

    this.disposed = true;
    this.unlisteners.forEach((unlisten) => unlisten());
    this.unlisteners = [];
  }

  // Private helper methods

  /**
   * Register this adapter's native `voice:*` listeners — the only set in the
   * app. Registration is async: if the adapter is disposed before it
   * finishes, the late registrations are released at once instead of
   * lingering next to a newer adapter's set (which ran every event twice).
   */
  private async setupEventListeners() {
    const settled = await Promise.allSettled([
      listen<NativeSessionState>("voice:session_state", (event) => {
        const { epoch, state } = event.payload;
        console.log(`[TauriVoiceAdapter] State change: ${state} (session ${epoch})`);
        // Only the open session's own state counts: a late state of an
        // ended session (its connection closing) is not this one's.
        const session = this.session;
        if (!session || session.ended || session.nativeEpoch !== epoch) return;
        const next = mapNativeVoiceState(state);
        if (state === "Connected") {
          Sentry.addBreadcrumb({ category: "voice", message: "voice_connected_native", data: { channel_id: this.channelId ?? "" }, level: "info" });
        }
        this.setState(next.state, session.handle);
        if (next.lost) this.eventHandlers.onConnectionLost?.(session.handle);
      }),

      // Native sends a `voice_join` (told before it goes out)
      listen<{ epoch: number | null }>("voice:join_sent", (event) => {
        const { epoch } = event.payload;
        const handle = epoch === null ? undefined : this.unsentJoins.get(epoch);
        if (epoch === null || !handle) return; // another window's join
        // Joins go out in the order of their epochs: an older one that was
        // not sent by now was cancelled.
        for (const known of [...this.unsentJoins.keys()]) {
          if (known <= epoch) this.unsentJoins.delete(known);
        }
        this.eventHandlers.onJoinSent?.(handle);
      }),

      // Remote audio track events
      listen<{ user_id: string; source_type: string }>("voice:remote_track", (event) => {
        console.log(`[TauriVoiceAdapter] Remote track: ${event.payload.user_id}:${event.payload.source_type}`);
        // The existing onRemoteTrack callback expects a RemoteTrack object.
        // In Tauri mode, audio plays natively via CPAL — the frontend only needs
        // the presence info so the UI shows the participant.
        this.eventHandlers.onRemoteTrack?.({
          trackId: `${event.payload.user_id}:${event.payload.source_type}`,
          userId: event.payload.user_id,
          stream: null, // No MediaStream in Tauri — audio plays natively via CPAL
          muted: false,
        });
      }),

      listen<{ user_id: string }>("voice:remote_track_removed", (event) => {
        console.log(`[TauriVoiceAdapter] Remote track removed: ${event.payload.user_id}`);
        this.eventHandlers.onRemoteTrackRemoved?.(event.payload.user_id);
      }),

      // Screen share track events
      listen<{ user_id: string; stream_id: string; source_type: string }>("voice:screen_share_track", (event) => {
        console.log(`[TauriVoiceAdapter] Screen share track: ${event.payload.user_id}:${event.payload.stream_id}`);
        this.eventHandlers.onScreenShareTrack?.(
          event.payload.user_id,
          event.payload.stream_id,
          null,
        );
      }),

      listen<{ user_id: string; stream_id: string; source_type: string }>("voice:screen_share_track_removed", (event) => {
        console.log(`[TauriVoiceAdapter] Screen share removed: ${event.payload.user_id}:${event.payload.stream_id}`);
        this.eventHandlers.onScreenShareTrackRemoved?.(event.payload.user_id, event.payload.stream_id);
      }),

      // Webcam track events
      listen<{ user_id: string; stream_id: string; source_type: string }>("voice:webcam_track", (event) => {
        console.log(`[TauriVoiceAdapter] Webcam track: ${event.payload.user_id}`);
        this.eventHandlers.onWebcamTrack?.(event.payload.user_id, null);
      }),

      listen<{ user_id: string; stream_id: string; source_type: string }>("voice:webcam_track_removed", (event) => {
        console.log(`[TauriVoiceAdapter] Webcam removed: ${event.payload.user_id}`);
        this.eventHandlers.onWebcamTrackRemoved?.(event.payload.user_id);
      }),

      // VAD speaking indicator
      listen<{ kind: "screen" | "webcam"; stream_id: string | null; reason?: string }>(
        "voice:local_capture_ended",
        (event) => {
          const { kind, stream_id, reason } = event.payload;
          // Only a capture this window still holds counts (by its id).
          if (kind === "screen" && (!stream_id || !this.activeScreenShares.has(stream_id))) return;
          if (kind === "webcam" && (!this.webcamActive || stream_id !== this.webcamId)) return;
          this.eventHandlers.onLocalMediaEnded?.(kind, kind === "screen" ? stream_id : null, reason);
        },
      ),
      listen<boolean>("voice:speaking", (event) => {
        this.eventHandlers.onSpeakingChange?.(event.payload);
      }),

      // Microphone/speaker stream died (unplugged, stalled, failed to open)
      listen<AudioStreamError>("voice:audio_error", (event) => {
        console.warn("[TauriVoiceAdapter] Audio error:", event.payload);
        this.eventHandlers.onAudioError?.(event.payload);
      }),

      // ...and works again (callbacks resumed, or another device chosen)
      listen<AudioStreamError>("voice:audio_recovered", (event) => {
        this.eventHandlers.onAudioRecovered?.(event.payload);
      }),
    ]);

    const handles = settled.flatMap((r) => (r.status === "fulfilled" ? [r.value] : []));
    const failed = settled.find((r) => r.status === "rejected");
    if (failed || this.disposed) {
      // Never keep a partial set: release what did register.
      for (const unlisten of handles) unlisten();
      if (failed) throw failed.reason;
      return;
    }
    this.unlisteners.push(...handles);
  }

  /** Report `state` for `session` (ignored once that session has ended). */
  private setState(state: VoiceConnectionState, session: VoiceSessionHandle) {
    if (this.session?.handle.token !== session.token) return;
    this.state = state;
    this.eventHandlers.onStateChange?.(state, session);
  }

  private mapTauriError(err: unknown): VoiceError {
    const message = typeof err === "string" ? err : String(err);

    // Try to parse common error patterns
    if (message.includes("permission") || message.includes("denied")) {
      return {
        type: "permission_denied",
        message: "Microphone access denied",
      };
    }

    // Before the generic "device" match below, which would swallow these.
    if (message.includes("system default is used")) {
      // A switch failed and capture fell back to the default: say so.
      return { type: "unknown", message };
    }

    if (message.includes("in use") || message.includes("busy")) {
      return {
        type: "device_in_use",
        message: "Audio device is in use",
      };
    }

    if (message.includes("not found") || message.includes("device")) {
      return {
        type: "device_not_found",
        message: "Audio device not found",
      };
    }

    if (message.includes("Already in a voice channel")) {
      return {
        type: "already_connected",
        channelId: this.channelId || "unknown",
      };
    }

    if (
      message.includes("Not connected") ||
      message.includes("not initialized")
    ) {
      return {
        type: "not_connected",
      };
    }

    return {
      type: "unknown",
      message,
    };
  }
}
