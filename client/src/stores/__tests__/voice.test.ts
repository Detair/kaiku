import { beforeEach, describe, expect, it, vi } from "vitest";

const mockAdapter = {
  join: vi.fn(),
  leave: vi.fn().mockResolvedValue({ ok: true }),
  teardown: vi.fn().mockResolvedValue({ ok: true }),
  setMute: vi.fn(),
  setDeafen: vi.fn(),
  setEventHandlers: vi.fn(),
  getConnectionMetrics: vi.fn(),
  getScreenShareInfo: vi.fn(),
  getAllScreenShareInfo: vi.fn().mockReturnValue([]),
  startScreenShare: vi.fn(),
  stopScreenShare: vi.fn(),
  stopAllScreenShares: vi.fn(),
  isScreenSharing: vi.fn().mockReturnValue(false),
  startWebcam: vi.fn(),
  stopWebcam: vi.fn(),
  handlePublisherAnswer: vi.fn(),
  handleSubscriberOffer: vi.fn(),
  handleIceCandidate: vi.fn(),
  setVadConfig: vi.fn(),
  setInputDevice: vi.fn().mockResolvedValue({ ok: true }),
  setOutputDevice: vi.fn().mockResolvedValue({ ok: true }),
};

vi.mock("@/lib/webrtc", () => ({
  createVoiceAdapter: vi.fn(() => mockAdapter),
  getVoiceAdapter: vi.fn(() => mockAdapter),
}));

vi.mock("@/lib/tauri", () => ({
  wsSend: vi.fn(),
  wsScreenShareStart: vi.fn(),
  wsScreenShareStop: vi.fn(),
  wsWebcamStart: vi.fn(),
  wsWebcamStop: vi.fn(),
}));

vi.mock("@/stores/channels", () => ({
  channelsState: {
    channels: [
      { id: "ch-1", name: "voice-1", channel_type: "voice", guild_id: "g1" },
      { id: "ch-2", name: "voice-2", channel_type: "voice", guild_id: "g1" },
    ],
  },
}));

vi.mock("@/stores/settings", () => ({
  updateAudioSetting: vi.fn().mockResolvedValue(undefined),
  appSettings: vi.fn(() => ({
    voice: {
      push_to_talk: false,
      push_to_talk_key: null,
      push_to_talk_release_delay: 200,
      push_to_mute: false,
      push_to_mute_key: null,
      push_to_mute_release_delay: 200,
      voice_activity_detection: false,
      vad_threshold: 0.5,
    },
  })),
}));

vi.mock("@/components/ui/Toast", () => ({
  showToast: vi.fn(),
  dismissToast: vi.fn(),
}));

vi.mock("@/lib/pttManager", () => ({
  PttController: vi.fn().mockImplementation(() => ({
    activate: vi.fn(),
    deactivate: vi.fn(),
    isPttOrPtmEnabled: vi.fn().mockReturnValue(false),
  })),
  createTauriPttListeners: vi.fn().mockResolvedValue(vi.fn()),
}));

const viewerSpy = vi.hoisted(() => ({ removeTracksOfUser: vi.fn() }));
vi.mock("@/stores/screenShareViewer", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/stores/screenShareViewer")>()),
  removeTracksOfUser: viewerSpy.removeTracksOfUser,
}));
vi.mock("@/stores/auth", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@/stores/auth")>()),
  currentUser: () => ({ id: "me" }),
}));

import {
  voiceState,
  setVoiceState,
  joinVoice,
  leaveVoice,
  startScreenShare,
  toggleMute,
  toggleDeafen,
  setSpeaking,
  getParticipants,
  isInVoice,
  isInChannel,
  getVoiceChannelInfo,
  getLocalMetrics,
  getParticipantMetrics,
  handleVoiceUserStats,
  updateVadFromSettings,
  isPttActive,
  applyStoredAudioDevices,
  applyStoredNoiseSuppression,
  trayVoiceReport,
  handleTrayVoiceAction,
  remoteAudioElementCount,
  handleVoiceRemoved,
  wasRemovedFrom,
} from "../voice";
import { appSettings } from "@/stores/settings";
import type { VoiceAdapter } from "@/lib/webrtc/types";

/** Every handler installed on the adapter so far (owner and store). */
function adapterHandlers(): Record<string, (...args: never[]) => void> {
  return Object.assign(
    {},
    ...mockAdapter.setEventHandlers.mock.calls.map(([handlers]) => handlers),
  );
}

/** The adapter reports a media state for the session joined last. */
function mediaState(state: string): void {
  const calls = mockAdapter.join.mock.calls;
  const session = calls[calls.length - 1]?.[0];
  (adapterHandlers().onStateChange as (s: string, session: unknown) => void)(state, session);
}

describe("voice store", () => {
  beforeEach(async () => {
    // End whatever the previous test left with the voice owner.
    await leaveVoice();
    vi.clearAllMocks();
    setVoiceState({
      state: "disconnected",
      channelId: null,
      muted: false,
      deafened: false,
      speaking: false,
      participants: {},
      error: null,
      screenSharing: false,
      screenShares: [],
      webcamActive: false,
      webcams: [],
      sessionId: null,
      connectedAt: null,
      localMetrics: null,
      participantMetrics: new Map(),
    });
  });

  describe("initial state", () => {
    it("is disconnected with defaults", () => {
      expect(voiceState.state).toBe("disconnected");
      expect(voiceState.channelId).toBeNull();
      expect(voiceState.muted).toBe(false);
      expect(voiceState.deafened).toBe(false);
      expect(voiceState.speaking).toBe(false);
      expect(voiceState.participants).toEqual({});
      expect(voiceState.error).toBeNull();
    });
  });

  it("mute shows without a channel session listening (direct call)", async () => {
    setVoiceState({ state: "disconnected", muted: false });
    mockAdapter.setMute.mockResolvedValue({ ok: true });
    await toggleMute();
    expect(voiceState.muted).toBe(true);
    await toggleMute();
    expect(mockAdapter.setMute).toHaveBeenLastCalledWith(false);
    expect(voiceState.muted).toBe(false);
  });

  it("unmuting while deafened also undeafens", async () => {
    setVoiceState({ state: "disconnected", muted: true, deafened: true });
    mockAdapter.setMute.mockResolvedValue({ ok: true });
    mockAdapter.setDeafen.mockResolvedValue({ ok: true });
    await toggleMute();
    expect(mockAdapter.setDeafen).toHaveBeenLastCalledWith(false);
    expect(mockAdapter.setMute).toHaveBeenLastCalledWith(false);
    expect(voiceState.muted).toBe(false);
    expect(voiceState.deafened).toBe(false);
  });

  describe("isInVoice", () => {
    it("returns true when connected", () => {
      setVoiceState({ state: "connected" });

      expect(isInVoice()).toBe(true);
    });

    it("returns false when disconnected", () => {
      expect(isInVoice()).toBe(false);
    });

    it("returns false when connecting", () => {
      setVoiceState({ state: "connecting" });

      expect(isInVoice()).toBe(false);
    });
  });

  describe("isInChannel", () => {
    it("returns true for matching channel", () => {
      setVoiceState({ state: "connected", channelId: "ch-1" });

      expect(isInChannel("ch-1")).toBe(true);
    });

    it("returns false for different channel", () => {
      setVoiceState({ state: "connected", channelId: "ch-1" });

      expect(isInChannel("ch-2")).toBe(false);
    });

    it("counts reconnecting as still in the channel", () => {
      setVoiceState({ state: "reconnecting", channelId: "ch-1" });

      expect(isInChannel("ch-1")).toBe(true);
    });

    it("returns false when disconnected", () => {
      expect(isInChannel("ch-1")).toBe(false);
    });
  });

  describe("getParticipants", () => {
    it("returns empty array when no participants", () => {
      expect(getParticipants()).toEqual([]);
    });

    it("returns array of participants", () => {
      setVoiceState("participants", {
        u1: {
          user_id: "u1",
          muted: false,
          speaking: false,
          screen_sharing: false,
        },
        u2: {
          user_id: "u2",
          muted: true,
          speaking: false,
          screen_sharing: false,
        },
      });

      expect(getParticipants()).toHaveLength(2);
    });
  });

  describe("getVoiceChannelInfo", () => {
    it("returns null when disconnected", () => {
      expect(getVoiceChannelInfo()).toBeNull();
    });

    it("returns channel info when connected to known channel", () => {
      setVoiceState({ state: "connected", channelId: "ch-1" });

      const info = getVoiceChannelInfo();
      expect(info?.id).toBe("ch-1");
      expect(info?.name).toBe("voice-1");
    });

    it("returns 'Unknown Channel' for unknown channel", () => {
      setVoiceState({ state: "connected", channelId: "unknown-ch" });

      const info = getVoiceChannelInfo();
      expect(info?.id).toBe("unknown-ch");
      expect(info?.name).toBe("Unknown Channel");
    });
  });

  describe("handleVoiceUserStats", () => {
    it("updates participant metrics for matching channel", () => {
      setVoiceState({ state: "connected", channelId: "ch-1" });

      handleVoiceUserStats({
        channel_id: "ch-1",
        user_id: "u1",
        latency: 25,
        packet_loss: 0.5,
        jitter: 3,
        quality: 3,
      });

      const metrics = getParticipantMetrics("u1");
      expect(metrics?.latency).toBe(25);
      expect(metrics?.packetLoss).toBe(0.5);
      expect(metrics?.quality).toBe("good");
    });

    it("ignores stats for wrong channel", () => {
      setVoiceState({ state: "connected", channelId: "ch-1" });

      handleVoiceUserStats({
        channel_id: "ch-other",
        user_id: "u1",
        latency: 25,
        packet_loss: 0,
        jitter: 0,
        quality: 3,
      });

      expect(getParticipantMetrics("u1")).toBeUndefined();
    });
  });

  describe("setSpeaking", () => {
    it("sets speaking state", () => {
      setSpeaking(true);

      expect(voiceState.speaking).toBe(true);

      setSpeaking(false);

      expect(voiceState.speaking).toBe(false);
    });
  });

  describe("getLocalMetrics", () => {
    it("returns null when not connected", () => {
      expect(getLocalMetrics()).toBeNull();
    });

    it("returns stored metrics", () => {
      const metrics = {
        latency: 20,
        packetLoss: 0,
        jitter: 1,
        quality: "good" as const,
        timestamp: Date.now(),
      };
      setVoiceState({ localMetrics: metrics });

      expect(getLocalMetrics()).toEqual(metrics);
    });
  });

  describe("short media outage (A8)", () => {
    function handlers() {
      return adapterHandlers() as unknown as {
        onRemoteTrack: (t: { userId: string; trackId: string; stream: MediaStream; muted: boolean }) => void;
      };
    }

    it("keeps remote audio through disconnected → connected", async () => {
      mockAdapter.join.mockResolvedValue({ ok: true });
      await joinVoice("ch-1");
      const h = handlers();
      mediaState("connected");
      const stream = { id: "u2:microphone" } as unknown as MediaStream;
      vi.spyOn(HTMLMediaElement.prototype, "play").mockResolvedValue(undefined);
      h.onRemoteTrack({ userId: "u2", trackId: "t1", stream, muted: false });
      expect(remoteAudioElementCount()).toBe(1);

      mediaState("reconnecting");
      expect(voiceState.state).toBe("reconnecting");
      expect(remoteAudioElementCount()).toBe(1);
      expect(document.querySelectorAll('audio[data-stream-id="u2:microphone"]').length).toBe(1);

      mediaState("connected");
      expect(voiceState.state).toBe("connected");
      expect(remoteAudioElementCount()).toBe(1);

      mediaState("disconnected");
      expect(remoteAudioElementCount()).toBe(0);
      expect(document.querySelectorAll('audio[data-stream-id="u2:microphone"]').length).toBe(0);
    });

    it("a state of a session the store is not in changes nothing", async () => {
      mockAdapter.join.mockResolvedValue({ ok: true });
      await joinVoice("ch-1");
      mediaState("connected");
      const report = adapterHandlers().onStateChange as (s: string, session: unknown) => void;
      // The end of an older session, reported late.
      report("disconnected", { token: -1, channelId: "ch-0" });
      report("disconnected", null);
      expect(voiceState.state).toBe("connected");
      expect(voiceState.channelId).toBe("ch-1");
    });
  });

  describe("voice_removed (C31)", () => {
    it("tears down without voice_leave, clears state and says why", async () => {
      const { showToast } = await import("@/components/ui/Toast");
      const { wsSend } = await import("@/lib/tauri");
      mockAdapter.join.mockResolvedValue({ ok: true });
      await joinVoice("ch-1");
      setVoiceState({ state: "connected", participants: { u2: { user_id: "u2", muted: false, speaking: false, screen_sharing: false } } });

      await handleVoiceRemoved("ch-1", "channel_deleted");

      expect(mockAdapter.teardown).toHaveBeenCalledTimes(1);
      expect(mockAdapter.leave).not.toHaveBeenCalled();
      expect(wsSend).not.toHaveBeenCalledWith(expect.objectContaining({ type: "voice_leave" }));
      expect(voiceState.state).toBe("disconnected");
      expect(voiceState.channelId).toBeNull();
      expect(voiceState.participants).toEqual({});
      expect(wasRemovedFrom("ch-1")).toBe(true);
      expect(showToast).toHaveBeenCalledWith(
        expect.objectContaining({ title: "The voice channel was deleted." }),
      );
    });

    it.each(["kicked", "banned", "permission_lost", "channel_deleted", "session_replaced", "new_reason"])(
      "%s: no voice_leave and no adapter leave go out (the server already removed the peer)",
      async (reason) => {
        const { wsSend, wsScreenShareStop, wsWebcamStop } = await import("@/lib/tauri");
        mockAdapter.join.mockResolvedValue({ ok: true });
        await joinVoice("ch-1");
        vi.mocked(wsSend).mockClear();
        mockAdapter.leave.mockClear();
        await handleVoiceRemoved("ch-1", reason);
        expect(mockAdapter.leave).not.toHaveBeenCalled();
        expect(wsSend).not.toHaveBeenCalledWith(expect.objectContaining({ type: "voice_leave" }));
        expect(wsScreenShareStop).not.toHaveBeenCalled();
        expect(wsWebcamStop).not.toHaveBeenCalled();
      },
    );

    it("treats an unknown reason like kicked", async () => {
      const { showToast } = await import("@/components/ui/Toast");
      mockAdapter.join.mockResolvedValue({ ok: true });
      await joinVoice("ch-1");
      await handleVoiceRemoved("ch-1", "something_new");
      expect(showToast).toHaveBeenCalledWith(
        expect.objectContaining({ title: "You were removed from the voice channel." }),
      );
    });

    it("ignores a removal for another channel", async () => {
      mockAdapter.join.mockResolvedValue({ ok: true });
      await joinVoice("ch-1");
      await handleVoiceRemoved("ch-2", "kicked");
      expect(mockAdapter.teardown).not.toHaveBeenCalled();
      expect(voiceState.channelId).toBe("ch-1");
    });

    it("an own join clears the removal mark", async () => {
      mockAdapter.join.mockResolvedValue({ ok: true });
      await joinVoice("ch-1");
      await handleVoiceRemoved("ch-1", "kicked");
      await joinVoice("ch-1");
      expect(wasRemovedFrom("ch-1")).toBe(false);
    });
  });

  describe("joinVoice", () => {
    it("joins voice channel on success", async () => {
      mockAdapter.join.mockResolvedValue({ ok: true });

      await joinVoice("ch-1");

      expect(mockAdapter.setEventHandlers).toHaveBeenCalled();
      expect(mockAdapter.join).toHaveBeenCalledWith({ token: expect.any(Number), channelId: "ch-1" });
      expect(voiceState.sessionId).not.toBeNull();
      expect(voiceState.connectedAt).not.toBeNull();
    });

    it("tells the user when the microphone or speaker stops working", async () => {
      const { showToast } = await import("@/components/ui/Toast");
      mockAdapter.join.mockResolvedValue({ ok: true });
      await joinVoice("ch-1");

      const handlers = adapterHandlers() as unknown as {
        onAudioError: (e: { kind: string; device: string }) => void;
        onAudioRecovered: (e: { kind: string; device: string }) => void;
      };
      handlers.onAudioError({ kind: "capture_failed", device: "USB Mic" });
      expect(showToast).toHaveBeenCalledWith(
        expect.objectContaining({
          type: "error",
          title: "Microphone stopped working. Check your audio settings.",
          message: "USB Mic",
          duration: 0,
        }),
      );

      handlers.onAudioError({ kind: "playback_failed", device: "Headset" });
      expect(showToast).toHaveBeenCalledWith(
        expect.objectContaining({
          type: "error",
          title: "Speaker stopped working. Check your audio settings.",
          message: "Headset",
        }),
      );
    });

    it("withdraws the notice when audio works again and ignores errors after leaving", async () => {
      const { showToast, dismissToast } = await import("@/components/ui/Toast");
      mockAdapter.join.mockResolvedValue({ ok: true });
      mockAdapter.leave.mockResolvedValue({ ok: true });
      await joinVoice("ch-1");
      const handlers = adapterHandlers() as unknown as {
        onAudioError: (e: { kind: string; device: string }) => void;
        onAudioRecovered: (e: { kind: string; device: string }) => void;
      };

      handlers.onAudioError({ kind: "capture_failed", device: "USB Mic" });
      const toastCalls = vi.mocked(showToast).mock.calls;
      const toastId = toastCalls[toastCalls.length - 1]?.[0].id;
      expect(toastId).toBeTruthy();

      vi.mocked(dismissToast).mockClear();
      handlers.onAudioRecovered({ kind: "capture_failed", device: "Other Mic" });
      expect(dismissToast).toHaveBeenCalledWith(toastId);

      await leaveVoice();
      vi.mocked(showToast).mockClear();
      // A stream error that races the leave must not show a stale notice.
      handlers.onAudioError({ kind: "capture_failed", device: "USB Mic" });
      expect(showToast).not.toHaveBeenCalled();
    });

    it("resets state on join error", async () => {
      mockAdapter.join.mockResolvedValue({
        ok: false,
        error: { type: "permission_denied", message: "Mic denied" },
      });

      await expect(joinVoice("ch-1")).rejects.toThrow("Microphone access denied");
      expect(voiceState.state).toBe("disconnected");
      expect(voiceState.channelId).toBeNull();
    });
  });

  describe("own screen preview and the share code", () => {
    it("leaving removes the own screen self-preview", async () => {
      mockAdapter.join.mockResolvedValue({ ok: true });
      await joinVoice("ch-1");
      viewerSpy.removeTracksOfUser.mockClear();
      await leaveVoice();
      await vi.waitFor(() => expect(viewerSpy.removeTracksOfUser).toHaveBeenCalledWith("me"));
    });

    it("a share code chunk that cannot load gives the load-failure text", async () => {
      vi.doMock("../mediaPublish", () => {
        throw new Error("chunk failed to load");
      });
      vi.spyOn(console, "error").mockImplementation(() => {});
      const result = await startScreenShare("medium");
      expect(result).toEqual({
        ok: false,
        error: "Part of Kaiku could not be loaded. Check your connection, then reload.",
      });
      vi.doUnmock("../mediaPublish");
    });
  });

  describe("leaveVoice", () => {
    it("resets all state", async () => {
      setVoiceState({
        state: "connected",
        channelId: "ch-1",
        participants: {
          u1: {
            user_id: "u1",
            muted: false,
            speaking: false,
            screen_sharing: false,
          },
        },
        sessionId: "sess-1",
        connectedAt: Date.now(),
      });
      mockAdapter.leave.mockResolvedValue({ ok: true });

      await leaveVoice();

      expect(voiceState.state).toBe("disconnected");
      expect(voiceState.channelId).toBeNull();
      expect(voiceState.participants).toEqual({});
      expect(voiceState.sessionId).toBeNull();
    });

    it("no-ops when already disconnected", async () => {
      await leaveVoice();

      expect(mockAdapter.leave).not.toHaveBeenCalled();
    });
  });

  describe("toggleMute", () => {
    it("toggles mute state via adapter", async () => {
      mockAdapter.setMute.mockResolvedValue({ ok: true });

      await toggleMute();

      expect(mockAdapter.setMute).toHaveBeenCalledWith(true);
    });
  });

  describe("toggleDeafen", () => {
    it("deafening also mutes", async () => {
      mockAdapter.setDeafen.mockResolvedValue({ ok: true });

      await toggleDeafen();

      expect(voiceState.deafened).toBe(true);
      expect(voiceState.muted).toBe(true);
    });

    it("undeafening preserves previous mute state", async () => {
      setVoiceState({ deafened: true, muted: true });
      mockAdapter.setDeafen.mockResolvedValue({ ok: true });

      await toggleDeafen();

      expect(voiceState.deafened).toBe(false);
      // muted stays true since it was the deafen-induced mute state
    });
  });

  describe("VAD config", () => {
    it("calls setVadConfig on join when PTT is not active", async () => {
      mockAdapter.join.mockResolvedValue({ ok: true });

      await joinVoice("ch-1");

      expect(mockAdapter.setVadConfig).toHaveBeenCalled();
    });

    it("updateVadFromSettings is no-op when disconnected", () => {
      mockAdapter.setVadConfig.mockClear();

      updateVadFromSettings();

      expect(mockAdapter.setVadConfig).not.toHaveBeenCalled();
    });

    it("updateVadFromSettings calls setVadConfig when connected", async () => {
      mockAdapter.join.mockResolvedValue({ ok: true });
      await joinVoice("ch-1");
      mockAdapter.setVadConfig.mockClear();

      setVoiceState({ state: "connected" });
      updateVadFromSettings();

      expect(mockAdapter.setVadConfig).toHaveBeenCalledWith(false, 0.5);
    });

    it("isPttActive returns false when no PTT controller", () => {
      expect(isPttActive()).toBe(false);
    });
  });

  describe("applyStoredAudioDevices", () => {
    const voiceSettings = {
      push_to_talk: false,
      push_to_talk_key: null,
      push_to_talk_release_delay: 200,
      push_to_mute: false,
      push_to_mute_key: null,
      push_to_mute_release_delay: 200,
      voice_activity_detection: false,
      vad_threshold: 0.5,
    };

    beforeEach(() => {
      mockAdapter.setInputDevice.mockClear();
      mockAdapter.setOutputDevice.mockClear();
    });

    it("applies stored input and output devices to the adapter", async () => {
      vi.mocked(appSettings).mockReturnValueOnce({
        voice: voiceSettings,
        audio: { input_device: "Mic A", output_device: "Speakers B" },
      } as unknown as ReturnType<typeof appSettings>);

      await applyStoredAudioDevices(mockAdapter as unknown as VoiceAdapter);

      expect(mockAdapter.setInputDevice).toHaveBeenCalledWith("Mic A");
      expect(mockAdapter.setOutputDevice).toHaveBeenCalledWith("Speakers B");
    });

    it("skips adapter calls when no devices are stored (system default)", async () => {
      vi.mocked(appSettings).mockReturnValueOnce({
        voice: voiceSettings,
        audio: { input_device: null, output_device: null },
      } as unknown as ReturnType<typeof appSettings>);

      await applyStoredAudioDevices(mockAdapter as unknown as VoiceAdapter);

      expect(mockAdapter.setInputDevice).not.toHaveBeenCalled();
      expect(mockAdapter.setOutputDevice).not.toHaveBeenCalled();
    });

    it("does not throw when applying a device fails", async () => {
      vi.mocked(appSettings).mockReturnValueOnce({
        voice: voiceSettings,
        audio: { input_device: null, output_device: "Unplugged" },
      } as unknown as ReturnType<typeof appSettings>);
      mockAdapter.setOutputDevice.mockResolvedValueOnce({
        ok: false,
        error: { type: "device_not_found", message: "gone" },
      });

      await expect(
        applyStoredAudioDevices(mockAdapter as unknown as VoiceAdapter),
      ).resolves.toBeUndefined();
    });

    it("clears a stored device the adapter could not apply (browser)", async () => {
      const { updateAudioSetting } = await import("@/stores/settings");
      vi.mocked(updateAudioSetting).mockClear();
      vi.mocked(appSettings).mockReturnValueOnce({
        voice: voiceSettings,
        audio: { input_device: "Stale", output_device: "Speakers" },
      } as unknown as ReturnType<typeof appSettings>);
      mockAdapter.setInputDevice.mockResolvedValueOnce({
        ok: false,
        error: { type: "device_not_found", message: "gone" },
      });

      await applyStoredAudioDevices(mockAdapter as unknown as VoiceAdapter);

      expect(updateAudioSetting).toHaveBeenCalledTimes(1);
      expect(updateAudioSetting).toHaveBeenCalledWith("input_device", null);
    });

    it("keeps the stored device on a transient failure", async () => {
      const { updateAudioSetting } = await import("@/stores/settings");
      vi.mocked(updateAudioSetting).mockClear();
      vi.mocked(appSettings).mockReturnValueOnce({
        voice: voiceSettings,
        audio: { input_device: "Busy", output_device: "Spk" },
      } as unknown as ReturnType<typeof appSettings>);
      mockAdapter.setInputDevice.mockResolvedValueOnce({
        ok: false,
        error: { type: "device_in_use", message: "busy" },
      });
      mockAdapter.setOutputDevice.mockResolvedValueOnce({
        ok: false,
        error: { type: "permission_denied", message: "no" },
      });
      await applyStoredAudioDevices(mockAdapter as unknown as VoiceAdapter);
      expect(updateAudioSetting).not.toHaveBeenCalled();
    });

    it("applies the stored noise-suppression preference before joining (browser)", async () => {
      const setNs = vi.fn().mockResolvedValue({ ok: true });
      const fake = { isNoiseSuppressionEnabled: () => true, setNoiseSuppression: setNs };
      vi.mocked(appSettings).mockReturnValueOnce({
        voice: voiceSettings,
        audio: { noise_suppression: false },
      } as unknown as ReturnType<typeof appSettings>);
      await applyStoredNoiseSuppression(fake as unknown as VoiceAdapter);
      expect(setNs).toHaveBeenCalledWith(false);
    });

    it("joinVoice hands stored devices to the adapter before joining (browser)", async () => {
      const order: string[] = [];
      mockAdapter.setInputDevice.mockImplementationOnce(async (id: string) => {
        order.push(`input:${id}`);
        return { ok: true };
      });
      mockAdapter.setOutputDevice.mockImplementationOnce(async (id: string) => {
        order.push(`output:${id}`);
        return { ok: true };
      });
      mockAdapter.join.mockImplementationOnce(async () => {
        order.push("join");
        return { ok: true };
      });
      vi.mocked(appSettings).mockReturnValue({
        voice: voiceSettings,
        audio: { input_device: "USB Mic", output_device: "Headset" },
      } as unknown as ReturnType<typeof appSettings>);

      await joinVoice("ch-1");

      expect(order).toEqual(["input:USB Mic", "output:Headset", "join"]);
      expect(mockAdapter.setInputDevice).toHaveBeenCalledTimes(1);
    });

    it("joinVoice forgets a stored mic the join had to replace with the default", async () => {
      const { updateAudioSetting } = await import("@/stores/settings");
      vi.mocked(updateAudioSetting).mockClear();
      const fake = mockAdapter as unknown as { getInputDevice?: () => string | null };
      fake.getInputDevice = vi.fn(() => null);
      mockAdapter.join.mockResolvedValueOnce({ ok: true });
      vi.mocked(appSettings).mockReturnValue({
        voice: voiceSettings,
        audio: { input_device: "Stale Mic", output_device: null },
      } as unknown as ReturnType<typeof appSettings>);

      try {
        await joinVoice("ch-1");
      } finally {
        delete fake.getInputDevice;
      }

      expect(updateAudioSetting).toHaveBeenCalledWith("input_device", null);
    });

    it("joinVoice keeps a stored mic the join opened", async () => {
      const { updateAudioSetting } = await import("@/stores/settings");
      vi.mocked(updateAudioSetting).mockClear();
      const fake = mockAdapter as unknown as { getInputDevice?: () => string | null };
      fake.getInputDevice = vi.fn(() => "USB Mic");
      mockAdapter.join.mockResolvedValueOnce({ ok: true });
      vi.mocked(appSettings).mockReturnValue({
        voice: voiceSettings,
        audio: { input_device: "USB Mic", output_device: null },
      } as unknown as ReturnType<typeof appSettings>);

      try {
        await joinVoice("ch-1");
      } finally {
        delete fake.getInputDevice;
      }

      expect(updateAudioSetting).not.toHaveBeenCalled();
    });

    it("routes later remote audio through the adapter and forgets a gone speaker", async () => {
      const { updateAudioSetting } = await import("@/stores/settings");
      vi.mocked(updateAudioSetting).mockClear();
      const applyOutputDeviceTo = vi.fn().mockResolvedValue({
        ok: false,
        error: { type: "device_not_found", message: "gone" },
      });
      const fake = mockAdapter as unknown as { applyOutputDeviceTo?: unknown };
      fake.applyOutputDeviceTo = applyOutputDeviceTo;
      mockAdapter.join.mockResolvedValueOnce({ ok: true });
      vi.mocked(appSettings).mockReturnValue({
        voice: voiceSettings,
        audio: { input_device: null, output_device: "Stale Speaker" },
      } as unknown as ReturnType<typeof appSettings>);

      try {
        await joinVoice("ch-1");
        const calls = mockAdapter.setEventHandlers.mock.calls;
        const handlers = calls[calls.length - 1][0];
        const playSpy = vi
          .spyOn(HTMLMediaElement.prototype, "play")
          .mockResolvedValue(undefined);
        handlers.onRemoteTrack({
          trackId: "t",
          userId: "u-late",
          stream: { id: "s-late" } as unknown as MediaStream,
          muted: false,
        });
        await vi.waitFor(() =>
          expect(updateAudioSetting).toHaveBeenCalledWith("output_device", null),
        );
        playSpy.mockRestore();
        expect(applyOutputDeviceTo).toHaveBeenCalledTimes(1);
        expect(applyOutputDeviceTo.mock.calls[0][0].dataset.streamId).toBe("s-late");
        handlers.onRemoteTrackRemoved("u-late");
      } finally {
        delete fake.applyOutputDeviceTo;
      }
    });
  });
  describe("tray voice sync", () => {
    it("reports connecting as in voice", () => {
      expect(trayVoiceReport("connecting", false)).toEqual({ inVoice: true, muted: false });
      expect(trayVoiceReport("connected", true)).toEqual({ inVoice: true, muted: true });
      expect(trayVoiceReport("disconnected", false)).toEqual({ inVoice: false, muted: false });
    });

    it("tray Leave voice leaves the call", async () => {
      mockAdapter.join.mockResolvedValue({ ok: true });
      await joinVoice("ch-1");
      mediaState("connected");

      await handleTrayVoiceAction("leave");

      // The session that was joined is the one that is left.
      expect(mockAdapter.leave).toHaveBeenCalledWith(mockAdapter.join.mock.calls[0]?.[0]);
      expect(voiceState.state).toBe("disconnected");
    });

    it("tray Mute toggles mute only while in voice", async () => {
      mockAdapter.setMute.mockResolvedValue({ ok: true });

      await handleTrayVoiceAction("toggle_mute");
      expect(mockAdapter.setMute).not.toHaveBeenCalled();

      setVoiceState({ state: "connected", channelId: "ch-1" });
      await handleTrayVoiceAction("toggle_mute");
      expect(mockAdapter.setMute).toHaveBeenCalledWith(true);
    });
  });
});
