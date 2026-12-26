/**
 * VoiceAdapter Types and Interfaces
 *
 * Defines the interface that both browser and Tauri voice implementations must follow.
 */

import type { QualityLevel } from "../types";
import type { VoiceSessionHandle } from "./voiceSession";

export type { VoiceSessionHandle } from "./voiceSession";

/**
 * Voice connection states
 */
export type VoiceConnectionState =
  | "disconnected"
  | "requesting_media" // Getting microphone access
  | "connecting" // WebRTC handshake in progress
  | "connected"
  | "reconnecting";

/**
 * Explicit error types for voice operations
 */
export type VoiceError =
  | { type: "permission_denied"; message: string }
  | { type: "device_not_found"; message: string }
  | { type: "device_in_use"; message: string }
  | { type: "connection_failed"; reason: string; retriable: boolean }
  | { type: "server_rejected"; code: string; message: string }
  | { type: "ice_failed"; message: string }
  | { type: "timeout"; operation: string }
  | { type: "already_connected"; channelId: string }
  | { type: "not_connected" }
  | { type: "cancelled"; message: string }
  | { type: "not_found"; message: string }
  | { type: "hardware_error"; message: string }
  | { type: "constraint_error"; message: string }
  | { type: "unknown"; message: string };

/**
 * Result type for voice operations
 */
export type VoiceResult<T> =
  | { ok: true; value: T }
  | { ok: false; error: VoiceError };

/**
 * Remote audio track info
 */
export interface RemoteTrack {
  trackId: string; // Unique track identifier
  userId: string; // Who this track belongs to
  stream: MediaStream | null; // Audio stream for playback (null in Tauri — audio plays natively)
  muted: boolean; // Remote user's mute state
}

/**
 * A native audio stream stopped working (payload of the Tauri
 * `voice:audio_error` event, and of `voice:audio_recovered` when it works
 * again; wire format, hence snake_case values).
 */
export interface AudioStreamError {
  kind: "capture_failed" | "playback_failed";
  /** Device name as listed in the audio device settings. */
  device: string;
}

/**
 * Voice adapter events
 */
export interface VoiceAdapterEvents {
  /**
   * State of the media connection of `session` (the handle its join was
   * given). Ending a session reports `disconnected` for that session only;
   * a listener ignores states of sessions it does not hold.
   */
  onStateChange: (state: VoiceConnectionState, session: VoiceSessionHandle | null) => void;
  onError: (error: VoiceError, session?: VoiceSessionHandle | null) => void;
  onWarning?: (warning: { type: string; message: string }) => void;
  onRemoteTrack: (track: RemoteTrack, session?: VoiceSessionHandle | null) => void;
  onRemoteTrackRemoved: (userId: string) => void;
  onLocalMuteChange: (muted: boolean) => void;
  onSpeakingChange: (speaking: boolean) => void;
  /** Native only: the microphone or speaker stream died mid-call. */
  onAudioError?: (error: AudioStreamError) => void;
  /** Native only: audio of `error.kind` works again (withdraws onAudioError). */
  onAudioRecovered?: (error: AudioStreamError) => void;
  /**
   * The media connection of `session` failed for good (ICE `failed`). The
   * owner of that session starts the rejoin (C32); a short `disconnected`
   * is reported as `reconnecting` through onStateChange instead.
   */
  onConnectionLost?: (session: VoiceSessionHandle | null) => void;
  /**
   * The `voice_join` of `session` went out, so the server owes it an answer.
   * Reported before that answer can arrive, once per join, also when the
   * session has ended meanwhile.
   */
  onJoinSent?: (session: VoiceSessionHandle) => void;

  // Screen share events
  onScreenShareStarted?: (info: ScreenShareInfo) => void;
  onScreenShareStopped?: (userId: string, streamId: string, reason: string) => void;
  onScreenShareTrack?: (userId: string, streamId: string, track: MediaStreamTrack | null) => void;
  onScreenShareTrackRemoved?: (userId: string, streamId: string) => void;

  /**
   * A local capture ended by itself (the browser's "Stop sharing" bar, the
   * shared window closed, permission revoked, the portal session ended):
   * the owner runs its normal stop for it. `streamId` is null for the webcam.
   */
  onLocalMediaEnded?: (
    kind: "screen" | "webcam",
    streamId: string | null,
    /**
     * Why (`ended`, `no_frames`, `encoder_failed`, `not_sent`); the browser
     * reports `not_sent` when its offer's answer could not be applied.
     */
    reason?: string,
  ) => void;

  // Webcam events
  onWebcamTrack?: (userId: string, track: MediaStreamTrack | null) => void;
  onWebcamTrackRemoved?: (userId: string) => void;
}

/**
 * Audio device information
 */
export interface AudioDevice {
  deviceId: string;
  label: string;
  isDefault: boolean;
  /**
   * Offered by default. `false` only for ALSA devices (Linux desktop app)
   * that the curated list hides; shown with "Show all ALSA devices".
   * Absent means curated.
   */
  curated?: boolean;
  /**
   * Desktop app: the name older versions stored as the selected device.
   * A stored selection is matched by `deviceId` first, then by this name
   * (same order as the native backend). Absent in the browser.
   */
  legacyName?: string;
}

export interface AudioDeviceList {
  inputs: AudioDevice[]; // Microphones
  outputs: AudioDevice[]; // Speakers/Headphones
  /**
   * False when the browser hides device names until microphone permission
   * is granted. Absent means labels are available (native).
   */
  labelsAvailable?: boolean;
}

/**
 * Screen share quality tier
 */
export type ScreenShareQuality = "low" | "medium" | "high" | "premium";

/**
 * Options for starting a screen share
 */
export interface ScreenShareOptions {
  /**
   * Source ID from `enumerateCaptureSources`.
   * Required for the Tauri native adapter. Ignored by the browser adapter (uses `getDisplayMedia`).
   */
  sourceId?: string;
  quality?: ScreenShareQuality;
  withAudio?: boolean;
  /** Unique stream identifier. Auto-generated if not provided. */
  streamId?: string;
}

/** What a screen capture brings before it is published. */
export interface CapturedScreen {
  hasAudio: boolean;
  sourceLabel: string;
}

/**
 * A native capture source (monitor or window).
 * Returned by the Tauri `enumerate_capture_sources` command.
 */
export interface CaptureSource {
  id: string;
  name: string;
  source_type: "monitor" | "window";
  thumbnail: string | null;
  is_primary: boolean;
}

/**
 * Result of a screen share attempt
 */
export type ScreenShareResult =
  | { approved: true; stream: MediaStream }
  | {
      approved: false;
      reason: "user_cancelled" | "permission_denied" | "no_source";
    };

/**
 * Information about an active screen share
 */
export interface ScreenShareInfo {
  stream_id: string;
  user_id: string;
  username: string;
  source_label: string;
  has_audio: boolean;
  quality: ScreenShareQuality;
  started_at: string;
}

/**
 * Pre-capture permission check result
 */
export interface ScreenShareCheckResult {
  allowed: boolean;
  granted_quality: ScreenShareQuality;
  /**
   * Server code (`NO_PERMISSION`, `LIMIT_REACHED`, `NOT_IN_CHANNEL`; lowercase
   * on older servers). Compare via `normalizeCode`, show `screenShareCheckErrorText`.
   */
  error?: string;
}

/**
 * Options for starting a webcam
 */
export interface WebcamOptions {
  quality?: ScreenShareQuality;
  deviceId?: string;
}

// Re-export QualityLevel from shared types for convenience
export type { QualityLevel } from "../types";

/**
 * Connection metrics from WebRTC stats
 */
export interface ConnectionMetrics {
  latency: number; // RTT in ms
  packetLoss: number; // 0-100 percentage
  jitter: number; // ms
  quality: QualityLevel;
  timestamp: number;
}

/**
 * Raw payload of the native `voice_connection_stats` Tauri command
 * (snake_case wire format, see ConnectionStatsPayload in commands/voice.rs).
 * `null` fields mean "not measured yet"; the counters are cumulative —
 * interval loss is computed from deltas between polls.
 */
export interface RawConnectionStats {
  rtt_ms: number | null;
  jitter_ms: number | null;
  packets_lost: number;
  packets_received: number;
}

/**
 * Map latency/loss/jitter to a semantic quality tier.
 * Shared by the browser and Tauri adapters so both report identical tiers.
 */
export function computeQualityLevel(
  latency: number,
  loss: number,
  jitter: number,
): QualityLevel {
  // Semantic quality levels: good > warning > poor > unknown
  if (latency > 200 || loss > 3 || jitter > 50) return "poor";
  if (latency > 100 || loss > 1 || jitter > 30) return "warning";
  return "good";
}

/**
 * Interval packet loss percentage from cumulative lost/received counters
 * sampled at two points in time. Shared by both adapters (browser stats and
 * the native Tauri payload expose the same cumulative-counter shape).
 */
export function deltaLossPercent(
  prev: { lost: number; received: number } | null,
  lost: number,
  received: number,
): number {
  if (!prev) return 0;
  const deltaLost = lost - prev.lost;
  const deltaReceived = received - prev.received;
  const deltaTotal = deltaLost + deltaReceived;
  return deltaTotal > 0 ? (deltaLost / deltaTotal) * 100 : 0;
}

/**
 * Assemble a `ConnectionMetrics` from raw (unrounded) measurements.
 * The quality tier is computed from the RAW values, then the displayed
 * numbers are rounded — keeping browser and Tauri adapters identical at
 * threshold boundaries. Exported as a pure function so it can be
 * unit-tested without a WebRTC or Tauri runtime.
 */
export function buildConnectionMetrics(
  latency: number,
  packetLoss: number,
  jitter: number,
  timestamp: number,
): ConnectionMetrics {
  return {
    latency: Math.round(latency),
    packetLoss: Math.round(packetLoss * 100) / 100,
    jitter: Math.round(jitter),
    quality: computeQualityLevel(latency, packetLoss, jitter),
    timestamp,
  };
}

/**
 * Per-participant connection metrics
 */
export interface ParticipantMetrics {
  userId: string;
  latency: number;
  packetLoss: number;
  jitter: number;
  quality: QualityLevel;
}

/**
 * VoiceAdapter interface - implemented by both browser and Tauri
 *
 * Ensures feature parity between implementations and allows
 * future MLS E2EE integration as a drop-in replacement.
 */
export interface VoiceAdapter {
  // Lifecycle
  /**
   * Join `session.channelId` as the voice session `session` (see
   * `voiceSession.ts`). Everything the join acquires belongs to that
   * session. If the session is ended (`leave` / `teardown` with the same
   * handle) while the join is still waiting somewhere, the join releases
   * what it got when it resumes and returns a `cancelled` error. A session
   * of this adapter that is still open is ended first, by its own handle.
   */
  join(session: VoiceSessionHandle): Promise<VoiceResult<VoiceSessionHandle>>;
  /**
   * End `session` and tell the server (`voice_leave`, only if its
   * `voice_join` went out). Releases exactly what that session holds, at
   * once and before anything is awaited; a session the adapter no longer
   * knows is a no-op. Never touches another session.
   */
  leave(session: VoiceSessionHandle): Promise<VoiceResult<void>>;
  /**
   * End `session` without telling the server (no `voice_leave`): the
   * server already removed this peer (C31) or the socket was replaced
   * (C32); a `voice_leave` here could remove the user's peer on another
   * device. Otherwise like `leave`.
   */
  teardown(session: VoiceSessionHandle): Promise<VoiceResult<void>>;

  /**
   * Whether the publisher connection of `session` is alive right now, read
   * from the connection itself (not from the last state event). False for a
   * session the adapter does not hold.
   */
  probePublisher?(session: VoiceSessionHandle): Promise<boolean>;

  // Audio control
  setMute(muted: boolean): Promise<VoiceResult<void>>;
  setDeafen(deafened: boolean): Promise<VoiceResult<void>>;
  setNoiseSuppression(enabled: boolean): Promise<VoiceResult<void>>;
  /** Configure VAD noise gate. @param threshold 0.0–1.0 sensitivity (mapped to 0–100 internally). Mute state takes precedence over VAD gating. */
  setVadConfig(enabled: boolean, threshold: number): void;

  // Signaling (called by WebSocket store) — dual PeerConnection model
  handlePublisherAnswer(channelId: string, sdp: string): Promise<VoiceResult<void>>;
  handleSubscriberOffer(channelId: string, sdp: string): Promise<VoiceResult<string>>; // Returns answer SDP
  handleIceCandidate(
    channelId: string,
    candidate: string,
    pcType?: string,
  ): Promise<VoiceResult<void>>;

  // State
  getState(): VoiceConnectionState;
  getChannelId(): string | null;
  isMuted(): boolean;
  isDeafened(): boolean;
  isNoiseSuppressionEnabled(): boolean;

  /** Get current connection metrics from WebRTC stats */
  getConnectionMetrics(): Promise<ConnectionMetrics | null>;

  // Event registration
  setEventHandlers(handlers: Partial<VoiceAdapterEvents>): void;

  // Microphone Test (local only, no server connection)
  startMicTest(deviceId?: string): Promise<VoiceResult<void>>;
  stopMicTest(): Promise<VoiceResult<void>>;
  getMicTestLevel(): number; // Returns 0-100 volume level

  // Device enumeration
  getAudioDevices(): Promise<VoiceResult<AudioDeviceList>>;
  /**
   * Browser only: ask for microphone permission (explicit user action) so
   * device names become visible, then re-enumerate.
   */
  requestDeviceLabels?(): Promise<VoiceResult<AudioDeviceList>>;
  setInputDevice(deviceId: string): Promise<VoiceResult<void>>;
  setOutputDevice(deviceId: string): Promise<VoiceResult<void>>;
  /**
   * Browser only: microphone id the next join / running call uses
   * (null = system default, also after a join fell back from a gone device).
   */
  getInputDevice?(): string | null;
  /**
   * Browser only: route a remote audio element created after
   * setOutputDevice() to the remembered speaker. device_not_found means the
   * speaker is gone (the adapter already fell back to the default output).
   */
  applyOutputDeviceTo?(audio: HTMLAudioElement): Promise<VoiceResult<void>>;
  /**
   * Per-person playback volume (0 = muted, 1 = unchanged, up to 2).
   * Native only; the browser plays remote audio through elements it owns.
   */
  setUserVolume?(userId: string, volume: number): Promise<VoiceResult<void>>;

  // Screen sharing. A share is captured first and published (tracks added,
  // renegotiated) only after the server accepted it (C30).
  /** Open the capture; nothing is sent. Cancelling the picker gives `cancelled`. */
  captureScreen(options: ScreenShareOptions & { streamId: string }): Promise<VoiceResult<CapturedScreen>>;
  /** Send the captured share (after `screen_share_started`). */
  publishScreenShare(streamId: string): Promise<VoiceResult<void>>;
  /** Stop a share, published or only captured. */
  stopScreenShare(streamId?: string): Promise<VoiceResult<void>>;
  stopAllScreenShares(): Promise<VoiceResult<void>>;
  isScreenSharing(): boolean;
  /** Get info about current screen share(s). Returns null if not sharing. */
  getScreenShareInfo(streamId?: string): { streamId: string; hasAudio: boolean; sourceLabel: string } | null;
  /** Get info for all active screen shares. */
  getAllScreenShareInfo(): { streamId: string; hasAudio: boolean; sourceLabel: string }[];
  /** Get the video track for a local screen share. */
  getScreenShareTrack(streamId: string): MediaStreamTrack | null;
  /** Enumerate native capture sources (Tauri only). Returns null if not supported. */
  enumerateCaptureSources?(): Promise<CaptureSource[] | null>;

  // Webcam: captured first, published after `webcam_started` (C30).
  captureWebcam(options?: WebcamOptions): Promise<VoiceResult<void>>;
  publishWebcam(): Promise<VoiceResult<void>>;
  stopWebcam(): Promise<VoiceResult<void>>;
  isWebcamActive(): boolean;

  // Cleanup
  dispose(): void;
}
