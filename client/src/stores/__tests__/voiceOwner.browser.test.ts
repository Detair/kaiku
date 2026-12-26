/**
 * One owner for the voice session (browser path).
 *
 * The voice store runs here against the REAL BrowserVoiceAdapter; only the
 * platform is faked (microphone, peer connections, ICE fetch, the socket).
 * Every platform step can be parked or given a delay, so user actions land
 * inside a join or a teardown exactly as they can in the app.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const realImmediate = setImmediate;

interface Deferred<T> {
  promise: Promise<T>;
  resolve: (value: T) => void;
}
function deferred<T>(): Deferred<T> {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((r) => {
    resolve = r;
  });
  return { promise, resolve };
}

// --- the socket -------------------------------------------------------------

type Sent = { type: string; channel_id?: string };
const sent: Sent[] = [];
/** Parked sends by message type: the send resolves when the test says so. */
const parkedSends = new Map<string, Deferred<void>[]>();
/** Delay of a send by message type, in (virtual) ms. */
const sendDelay = new Map<string, number>();

function parkSend(type: string): Deferred<void> {
  const gate = deferred<void>();
  parkedSends.set(type, [...(parkedSends.get(type) ?? []), gate]);
  return gate;
}

async function fakeWsSend(message: Sent): Promise<void> {
  sent.push(message);
  const gate = parkedSends.get(message.type)?.shift();
  if (gate) await gate.promise;
  const delay = sendDelay.get(message.type);
  if (delay) await new Promise((r) => setTimeout(r, delay));
}

/** Whether the server answers a ping (the socket is in fact alive). */
const pong = vi.hoisted(() => ({ answers: true }));

vi.mock("@/lib/tauri", () => ({
  wsPing: async () => {
    if (pong.answers) (await import("../voiceOwner")).voiceOwner.noteInbound();
  },
  wsSend: (m: Sent) => fakeWsSend(m),
  wsStatus: async () => ({ type: "connected" }),
  wsConnect: async () => undefined,
  getServerUrl: () => "http://test",
  getAccessToken: () => "tok",
  wsScreenShareStart: vi.fn(),
  wsScreenShareStop: vi.fn(),
  wsWebcamStart: vi.fn(),
  wsWebcamStop: vi.fn(),
}));

vi.mock("@/stores/channels", () => ({
  channelsState: { channels: [] },
}));

vi.mock("@/stores/auth", () => ({
  currentUser: () => null,
}));

vi.mock("@/lib/tauri/common", () => ({
  isTauri: () => false,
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

vi.mock("@/stores/webcamViewer", () => ({
  clearAll: vi.fn(),
  beginStopMemory: vi.fn(),
  addAvailableTrack: vi.fn(),
  removeAvailableTrack: vi.fn(),
}));

vi.mock("@/lib/pttManager", () => ({
  PttController: vi.fn().mockImplementation(() => ({
    activate: vi.fn(),
    deactivate: vi.fn(),
    isPttOrPtmEnabled: vi.fn().mockReturnValue(false),
  })),
  createTauriPttListeners: vi.fn().mockResolvedValue(vi.fn()),
}));

import {
  voiceState,
  setVoiceState,
  joinVoice,
  leaveVoice,
  handleVoiceRemoved,
  noteSignallingLost,
  noteSignallingUp,
  rejoinVoiceAfterReconnect,
} from "../voice";
import { resetVoiceAdapter } from "@/lib/webrtc";
import { showToast } from "@/components/ui/Toast";
import { voiceOwner } from "../voiceOwner";
import { noteVoiceRefused, noteVoiceSeated } from "../voiceShutdownHook";

// --- microphone and peer connections ---------------------------------------

interface FakeMic {
  stream: MediaStream;
  stop: ReturnType<typeof vi.fn>;
}
const mics: FakeMic[] = [];
const parkedMics: Deferred<void>[] = [];
let gum: ReturnType<typeof vi.fn>;

function newMic(): FakeMic {
  const stop = vi.fn();
  const track = {
    stop,
    enabled: true,
    kind: "audio",
    clone: () => ({ stop: vi.fn(), enabled: true, kind: "audio" }),
  };
  const mic: FakeMic = {
    stop,
    stream: {
      id: `mic-${mics.length}`,
      getTracks: () => [track],
      getAudioTracks: () => [track],
    } as unknown as MediaStream,
  };
  mics.push(mic);
  return mic;
}

/** The next getUserMedia call hangs (permission prompt) until released. */
function parkMic(): Deferred<void> {
  const gate = deferred<void>();
  parkedMics.push(gate);
  return gate;
}

const pcs: FakePc[] = [];
class FakePc {
  connectionState = "new";
  closed = false;
  tracks: unknown[] = [];
  onnegotiationneeded: (() => void) | null = null;
  onicecandidate: (() => void) | null = null;
  onconnectionstatechange: (() => void) | null = null;
  ontrack: (() => void) | null = null;
  constructor() {
    pcs.push(this);
  }
  addTrack(track: unknown) {
    this.tracks.push(track);
    return {};
  }
  getSenders() {
    return [];
  }
  close() {
    this.closed = true;
    this.connectionState = "closed";
  }
  /** The browser reports a new connection state. */
  report(state: string) {
    this.connectionState = state;
    this.onconnectionstatechange?.();
  }
}

const openMics = () => mics.filter((m) => m.stop.mock.calls.length === 0);
const openPcs = () => pcs.filter((pc) => !pc.closed);
const sentOf = (type: string, channel?: string) =>
  sent.filter((m) => m.type === type && (!channel || m.channel_id === channel));

/** Let everything that can run, run (microtasks, due timers, module loads). */
async function settle(rounds = 6): Promise<void> {
  for (let i = 0; i < rounds; i++) {
    await vi.advanceTimersByTimeAsync(0);
    await new Promise<void>((r) => realImmediate(r));
  }
}

/** The open publisher connection reports "connected". */
function publisherConnects(): void {
  const open = openPcs();
  expect(open).toHaveLength(2);
  open[0]!.report("connected");
}

/** Join `channelId` and reach "connected". */
async function inChannel(channelId: string): Promise<void> {
  await joinVoice(channelId);
  await settle();
  publisherConnects();
  expect(voiceState.state).toBe("connected");
  expect(voiceState.channelId).toBe(channelId);
}

describe("one owner for the voice session (browser adapter)", () => {
  beforeEach(async () => {
    vi.useFakeTimers();
    sent.length = 0;
    mics.length = 0;
    pcs.length = 0;
    parkedSends.clear();
    parkedMics.length = 0;
    sendDelay.clear();
    pong.answers = true;
    gum = vi.fn(async () => {
      const gate = parkedMics.shift();
      if (gate) await gate.promise;
      return newMic().stream;
    });
    vi.stubGlobal("RTCPeerConnection", FakePc);
    vi.stubGlobal("navigator", { mediaDevices: { getUserMedia: gum } });
    vi.stubGlobal(
      "fetch",
      vi.fn(async () => ({ ok: true, json: async () => ({ ice_servers: [] }) })),
    );
    for (const level of ["log", "info", "warn", "error"] as const) {
      vi.spyOn(console, level).mockImplementation(() => {});
    }
    await rejoinVoiceAfterReconnect(); // socket known up
    setVoiceState({ state: "disconnected", channelId: null, lostChannelId: null });
  });

  afterEach(async () => {
    for (const gates of parkedSends.values()) gates.forEach((g) => g.resolve());
    parkedMics.forEach((g) => g.resolve());
    await leaveVoice();
    await settle();
    resetVoiceAdapter();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it("A → B → C while A's leave is still running: only C is joined", async () => {
    await inChannel("A");
    const micA = mics[0]!;

    // A's teardown hangs in its last step (telling the server).
    const leaveOfA = parkSend("voice_leave");
    const toB = joinVoice("B").catch(() => undefined);
    await settle();
    // The user changes their mind before that leave has finished.
    const toC = joinVoice("C").catch(() => undefined);
    await settle();
    const sentAtLastClick = sent.length;
    expect(voiceState.channelId).toBe("C"); // the UI follows the click at once

    leaveOfA.resolve();
    await toB;
    await toC;
    await settle();
    await vi.advanceTimersByTimeAsync(30_000);
    await settle();

    expect(voiceState.channelId).toBe("C");
    expect(voiceState.state).toBe("connecting");
    // Exactly one voice_join after the last click, and it is for C.
    expect(sent.slice(sentAtLastClick).filter((m) => m.type === "voice_join")).toEqual([
      { type: "voice_join", channel_id: "C" },
    ]);
    // Nothing of B was ever acquired or announced.
    expect(sentOf("voice_join", "B")).toHaveLength(0);
    expect(gum).toHaveBeenCalledTimes(2); // A and C
    // A was torn down once; C's microphone and connections are the only ones.
    expect(sentOf("voice_leave", "A")).toHaveLength(1);
    expect(micA.stop).toHaveBeenCalledTimes(1);
    expect(openMics()).toHaveLength(1);
    expect(openPcs()).toHaveLength(2);

    publisherConnects();
    expect(voiceState.state).toBe("connected");
    expect(voiceState.channelId).toBe("C");
  });

  it("join A, leave, join A, join B, leave within 50 ms: left, nothing kept, no join after the leave", async () => {
    // A leave takes longer than the pause between the clicks.
    sendDelay.set("voice_leave", 25);

    const actions: Promise<unknown>[] = [];
    actions.push(joinVoice("A").catch(() => undefined));
    await vi.advanceTimersByTimeAsync(10);
    actions.push(leaveVoice());
    await vi.advanceTimersByTimeAsync(10);
    actions.push(joinVoice("A").catch(() => undefined));
    await vi.advanceTimersByTimeAsync(10);
    actions.push(joinVoice("B").catch(() => undefined));
    await vi.advanceTimersByTimeAsync(10);
    actions.push(leaveVoice()); // t = 40 ms
    const sentAtFinalLeave = sent.length;
    expect(voiceState.state).toBe("disconnected"); // left at once on screen
    expect(voiceState.channelId).toBeNull();

    await vi.advanceTimersByTimeAsync(5_000);
    await settle();
    await Promise.all(actions);
    await vi.advanceTimersByTimeAsync(30_000);
    await settle();

    expect(voiceState.state).toBe("disconnected");
    expect(voiceState.channelId).toBeNull();
    expect(openMics()).toHaveLength(0);
    expect(openPcs()).toHaveLength(0);
    expect(sent.slice(sentAtFinalLeave).filter((m) => m.type === "voice_join")).toHaveLength(0);
    // Every room that was joined on the server was also left there.
    for (const join of sentOf("voice_join")) {
      expect(sentOf("voice_leave", join.channel_id).length).toBeGreaterThan(0);
    }
  });

  it("a join waiting for microphone permission is abandoned: the late grant is stopped, the next channel is not delayed", async () => {
    const prompt = parkMic();
    const toA = joinVoice("A").catch(() => undefined);
    await settle();
    expect(gum).toHaveBeenCalledTimes(1);
    expect(voiceState.state).toBe("connecting");

    const left = leaveVoice();
    const toB = joinVoice("B").catch(() => undefined);
    await left;
    await toB; // resolves although A's prompt is still open
    await settle();
    expect(voiceState.channelId).toBe("B");
    expect(sentOf("voice_join")).toEqual([{ type: "voice_join", channel_id: "B" }]);
    publisherConnects();
    expect(voiceState.state).toBe("connected");
    const micB = mics[0]!;
    const pcsOfB = openPcs();

    // The user answers A's prompt much later.
    prompt.resolve();
    await toA;
    await settle();

    const lateMic = mics[1]!;
    expect(lateMic.stop).toHaveBeenCalledTimes(1);
    expect(micB.stop).not.toHaveBeenCalled();
    expect(openPcs()).toEqual(pcsOfB);
    expect(sentOf("voice_join", "A")).toHaveLength(0);
    expect(voiceState.state).toBe("connected");
    expect(voiceState.channelId).toBe("B");
  });

  it("a recovery attempt in flight is abandoned when the user switches channel", async () => {
    await inChannel("A");
    noteSignallingLost();
    expect(voiceState.state).toBe("reconnecting");
    const flow = rejoinVoiceAfterReconnect();
    const prompt = parkMic(); // the attempt's own join hangs on the microphone
    await vi.advanceTimersByTimeAsync(1000);
    await settle();
    expect(gum).toHaveBeenCalledTimes(2);

    const sentAtSwitch = sent.length;
    await joinVoice("B");
    await settle();
    expect(voiceState.channelId).toBe("B");
    publisherConnects();

    prompt.resolve();
    await settle();
    await vi.advanceTimersByTimeAsync(60_000);
    await settle();
    await flow;

    expect(sent.slice(sentAtSwitch).filter((m) => m.type === "voice_join")).toEqual([
      { type: "voice_join", channel_id: "B" },
    ]);
    expect(voiceState.channelId).toBe("B");
    expect(voiceState.state).toBe("connected");
    expect(voiceState.lostChannelId).toBeNull();
    expect(openMics()).toHaveLength(1);
    expect(openPcs()).toHaveLength(2);
  });

  it("voice_removed for the channel being left does not touch the one being joined", async () => {
    await inChannel("A");
    const prompt = parkMic(); // B's join waits for the microphone
    const toB = joinVoice("B").catch(() => undefined);
    await settle();

    await handleVoiceRemoved("A", "kicked");
    await settle();
    expect(voiceState.channelId).toBe("B");
    expect(voiceState.state).toBe("connecting");

    prompt.resolve();
    await toB;
    await settle();
    publisherConnects();
    expect(voiceState.state).toBe("connected");
    expect(voiceState.channelId).toBe("B");
    expect(sentOf("voice_join", "B")).toHaveLength(1);
    expect(openMics()).toHaveLength(1);
  });

  it("voice_removed for the held session tears it down and it is never rejoined", async () => {
    await inChannel("A");
    expect(await handleVoiceRemoved("A", "kicked")).toBe(true);
    await settle();

    expect(voiceState.state).toBe("disconnected");
    expect(voiceState.channelId).toBeNull();
    expect(openMics()).toHaveLength(0);
    expect(openPcs()).toHaveLength(0);
    expect(sentOf("voice_leave")).toHaveLength(0); // the server already removed the peer

    noteSignallingLost();
    void rejoinVoiceAfterReconnect();
    await vi.advanceTimersByTimeAsync(30_000);
    await settle();
    expect(sentOf("voice_join")).toHaveLength(1);
    expect(voiceState.lostChannelId).toBeNull();
  });

  it("a flapping socket that never carries the rejoin gives up 60 s after the first loss", async () => {
    await inChannel("A");
    noteSignallingLost(); // t = 0: the socket that carried the join is gone
    // The socket comes back and drops again before any attempt can start:
    // back at 10 s, 30 s and 50 s, gone again half a second later each time.
    await vi.advanceTimersByTimeAsync(10_000);
    for (let round = 0; round < 3; round++) {
      void rejoinVoiceAfterReconnect();
      await vi.advanceTimersByTimeAsync(500);
      noteSignallingLost();
      if (round < 2) await vi.advanceTimersByTimeAsync(19_500);
    }
    await vi.advanceTimersByTimeAsync(9_499); // t = 59.999 s
    expect(voiceState.state).toBe("reconnecting");
    expect(voiceState.channelId).toBe("A");

    await vi.advanceTimersByTimeAsync(1);
    await settle();
    expect(voiceState.state).toBe("disconnected");
    expect(voiceState.channelId).toBeNull();
    expect(voiceState.lostChannelId).toBe("A");
    expect(openMics()).toHaveLength(0);
    expect(sentOf("voice_join")).toHaveLength(1); // only the first join
  });

  it("a rejoin carried by the new socket at 59 s clears the 60 s deadline", async () => {
    await inChannel("A");
    noteSignallingLost(); // t = 0
    await vi.advanceTimersByTimeAsync(58_000);
    void rejoinVoiceAfterReconnect(); // t = 58 s, first attempt at 59 s
    await vi.advanceTimersByTimeAsync(1000);
    await settle();
    expect(sentOf("voice_join")).toHaveLength(2);

    await vi.advanceTimersByTimeAsync(5_000); // t = 64 s: past the deadline
    await settle();
    expect(voiceState.state).toBe("reconnecting");
    expect(voiceState.channelId).toBe("A");
    expect(voiceState.lostChannelId).toBeNull();

    publisherConnects();
    await settle();
    expect(voiceState.state).toBe("connected");
  });

  it("the signed-in session ends in a channel: microphone and connections are released before anything is awaited", async () => {
    await inChannel("A");
    const sentBefore = sent.length;

    voiceOwner.shutdown();
    // No await in between: this is the same turn as the sign-out click.
    expect(openMics()).toHaveLength(0);
    expect(openPcs()).toHaveLength(0);
    expect(voiceState.state).toBe("disconnected");
    expect(voiceState.channelId).toBeNull();

    // The next account's socket comes up within the minute.
    noteSignallingLost();
    void rejoinVoiceAfterReconnect();
    await vi.advanceTimersByTimeAsync(90_000);
    await settle();
    // Best effort the server was told once; nothing else was sent, nothing was acquired.
    expect(sent.slice(sentBefore)).toEqual([{ type: "voice_leave", channel_id: "A" }]);
    expect(gum).toHaveBeenCalledTimes(1);
    expect(voiceState.lostChannelId).toBeNull();
  });

  it("the signed-in session ends while a join waits for the microphone: the late grant is stopped, nothing is sent", async () => {
    const prompt = parkMic();
    const toA = joinVoice("A").catch(() => undefined);
    await settle();
    expect(gum).toHaveBeenCalledTimes(1);

    voiceOwner.shutdown();
    expect(voiceState.state).toBe("disconnected");
    prompt.resolve();
    await toA;
    await settle();
    await vi.advanceTimersByTimeAsync(90_000);

    expect(mics[0]!.stop).toHaveBeenCalledTimes(1);
    expect(openPcs()).toHaveLength(0);
    expect(sent).toHaveLength(0);
  });

  it("the signed-in session ends during a recovery attempt: released at once, no rejoin", async () => {
    await inChannel("A");
    noteSignallingLost();
    void rejoinVoiceAfterReconnect();
    const prompt = parkMic(); // the attempt's join waits for the microphone
    await vi.advanceTimersByTimeAsync(1000);
    await settle();
    expect(gum).toHaveBeenCalledTimes(2);

    voiceOwner.shutdown();
    expect(openMics()).toHaveLength(0);
    expect(openPcs()).toHaveLength(0);
    prompt.resolve();
    await settle();
    await vi.advanceTimersByTimeAsync(90_000);
    await settle();

    expect(openMics()).toHaveLength(0);
    expect(sentOf("voice_join")).toHaveLength(1); // only the very first join
    expect(voiceState.lostChannelId).toBeNull();
    expect(voiceState.state).toBe("disconnected");
  });

  it("the device slept for five minutes: no rejoin, microphone off, Rejoin offered", async () => {
    await inChannel("A");
    await vi.advanceTimersByTimeAsync(20_000);
    // Suspended: the clock moves on, no timer runs, no socket event arrives.
    vi.setSystemTime(Date.now() + 5 * 60_000);

    // On resume the socket turns out to be gone and reconnects.
    noteSignallingLost();
    expect(openMics()).toHaveLength(0); // at once
    void rejoinVoiceAfterReconnect();
    await vi.advanceTimersByTimeAsync(30_000);
    await settle();

    expect(sentOf("voice_join")).toHaveLength(1);
    expect(sentOf("voice_leave")).toHaveLength(0);
    expect(voiceState.state).toBe("disconnected");
    expect(voiceState.lostChannelId).toBe("A");
    expect(openPcs()).toHaveLength(0);
  });

  it("slept 8 hours, connections dead, the failure is reported 3 s after wake-up: no rejoin", async () => {
    await inChannel("A");
    await vi.advanceTimersByTimeAsync(20_000);
    vi.setSystemTime(Date.now() + 8 * 3_600_000);
    // Dead, but nothing has been reported: the connection object says so
    // when asked, and no pong comes back.
    pong.answers = false;
    openPcs()[0]!.connectionState = "disconnected";

    voiceOwner.wake(); // the page becomes visible again
    expect(voiceState.state).toBe("reconnecting"); // not shown as fine
    await vi.advanceTimersByTimeAsync(3_000);
    noteSignallingLost();
    void rejoinVoiceAfterReconnect();
    await vi.advanceTimersByTimeAsync(60_000);
    await settle();

    expect(voiceState.state).toBe("disconnected");
    expect(voiceState.lostChannelId).toBe("A");
    expect(openMics()).toHaveLength(0);
    expect(sentOf("voice_join")).toHaveLength(1);
  });

  it("slept 8 hours, connections dead and nothing is ever reported: given up within the probe window", async () => {
    await inChannel("A");
    await vi.advanceTimersByTimeAsync(20_000);
    vi.setSystemTime(Date.now() + 8 * 3_600_000);
    pong.answers = false;

    voiceOwner.wake();
    await vi.advanceTimersByTimeAsync(5_000);
    await settle();
    expect(voiceState.state).toBe("disconnected");
    expect(voiceState.lostChannelId).toBe("A");
    expect(openMics()).toHaveLength(0);
    await vi.advanceTimersByTimeAsync(120_000);
    expect(sentOf("voice_join")).toHaveLength(1);
  });

  it("slept 8 hours and the connection survived (fresh pong, publisher connected): the call goes on", async () => {
    await inChannel("A");
    await vi.advanceTimersByTimeAsync(20_000);
    vi.setSystemTime(Date.now() + 8 * 3_600_000);

    voiceOwner.wake();
    expect(voiceState.state).toBe("reconnecting"); // until it is verified
    await settle();
    expect(voiceState.state).toBe("connected");
    expect(openMics()).toHaveLength(1);
    expect(sentOf("voice_join")).toHaveLength(1);
    expect(voiceState.lostChannelId).toBeNull();
  });

  it("a clock correction during a healthy call changes nothing", async () => {
    await inChannel("A");
    await vi.advanceTimersByTimeAsync(20_000);
    vi.setSystemTime(Date.now() + 10 * 60_000); // the clock is set forward; the device is awake
    await vi.advanceTimersByTimeAsync(5 * 60_000);
    await settle();

    expect(voiceState.state).toBe("connected");
    expect(voiceState.channelId).toBe("A");
    expect(voiceState.lostChannelId).toBeNull();
    expect(openMics()).toHaveLength(1);
    expect(openPcs()).toHaveLength(2);
    expect(sentOf("voice_join")).toHaveLength(1);
    expect(sentOf("voice_leave")).toHaveLength(0);
  });

  it("slept twenty seconds and the socket stays away: given up 60 s after the last proof, not after the report", async () => {
    await inChannel("A");
    await vi.advanceTimersByTimeAsync(20_000);
    vi.setSystemTime(Date.now() + 20_000);
    noteSignallingLost();
    await vi.advanceTimersByTimeAsync(39_000);
    expect(voiceState.state).toBe("reconnecting");
    await vi.advanceTimersByTimeAsync(2_000);
    await settle();
    expect(voiceState.state).toBe("disconnected");
    expect(voiceState.lostChannelId).toBe("A");
    expect(openMics()).toHaveLength(0);
  });

  it("the device slept for twenty seconds: back in the channel", async () => {
    await inChannel("A");
    await vi.advanceTimersByTimeAsync(20_000);
    vi.setSystemTime(Date.now() + 20_000);
    noteSignallingLost();
    void rejoinVoiceAfterReconnect();
    await vi.advanceTimersByTimeAsync(1000);
    await settle();
    expect(sentOf("voice_join")).toHaveLength(2);
    publisherConnects();
    await settle();
    expect(voiceState.state).toBe("connected");
    expect(voiceState.lostChannelId).toBeNull();
  });

  describe("a refused join", () => {
    /** Nothing of a voice session is left and nothing starts one again. */
    async function expectOverForGood(joins: number): Promise<void> {
      expect(voiceState.state).toBe("disconnected");
      expect(voiceState.channelId).toBeNull();
      expect(openMics()).toHaveLength(0);
      expect(openPcs()).toHaveLength(0);
      const sentSoFar = sent.length;
      await vi.advanceTimersByTimeAsync(120_000);
      await settle();
      expect(sent).toHaveLength(sentSoFar);
      expect(sentOf("voice_join")).toHaveLength(joins);
      expect(voiceState.state).toBe("disconnected");
      expect(voiceState.lostChannelId).toBeNull(); // no "Rejoin" offer
      expect(voiceState.error).toBeNull();
    }

    beforeEach(() => {
      vi.mocked(showToast).mockClear();
      // A socket of its own: what an earlier one still owed is not answered.
      noteSignallingLost();
      noteSignallingUp();
    });

    it.each([
      ["CHANNEL_FULL", "This voice channel is full."],
      ["UNAUTHORIZED", "You don't have permission to join this voice channel."],
      ["JOIN_REFUSED", "You can't join this call."],
      ["CHANNEL_NOT_FOUND", "This voice channel no longer exists."],
    ])("%s ends the session at once and says why", async (code, text) => {
      await joinVoice("A");
      await settle();
      expect(voiceState.state).toBe("connecting");
      expect(openMics()).toHaveLength(1);

      noteVoiceRefused(code, "from the server");

      // In the same turn: nothing is awaited before the microphone is off.
      await expectOverForGood(1);
      expect(sentOf("voice_leave")).toHaveLength(0); // there is no seat to leave
      expect(showToast).toHaveBeenCalledTimes(1);
      expect(showToast).toHaveBeenCalledWith(expect.objectContaining({ title: text }));
    });

    it("the channel can be joined again afterwards", async () => {
      await joinVoice("A");
      await settle();
      noteVoiceRefused("CHANNEL_FULL", "");
      await settle();

      await inChannel("A");
      expect(sentOf("voice_join", "A")).toHaveLength(2);
      expect(openMics()).toHaveLength(1);
    });

    it.each(["RATE_LIMITED", "INTERNAL_ERROR", "DATABASE_ERROR"])(
      "%s is temporary: the join is tried again",
      async (code) => {
        await joinVoice("A");
        await settle();
        noteVoiceRefused(code, "");
        await settle();
        expect(voiceState.state).toBe("connecting");
        expect(openMics()).toHaveLength(1);
        expect(showToast).not.toHaveBeenCalled();

        openPcs()[0]!.report("failed");
        await vi.advanceTimersByTimeAsync(1000);
        await settle();
        expect(sentOf("voice_join", "A")).toHaveLength(2);

        // The second join has its own answer.
        noteVoiceRefused("CHANNEL_FULL", "");
        await expectOverForGood(2);
      },
    );

    it("the same codes change nothing once the seat is there", async () => {
      await joinVoice("A");
      await settle();
      noteVoiceSeated("A"); // the room state; media is still connecting
      noteVoiceRefused("UNAUTHORIZED", "");
      await settle();
      expect(voiceState.state).toBe("connecting");
      publisherConnects();
      // The answer to a share or camera start.
      noteVoiceRefused("UNAUTHORIZED", "");
      await settle();
      expect(voiceState.state).toBe("connected");
      expect(voiceState.channelId).toBe("A");
      expect(openMics()).toHaveLength(1);
      expect(showToast).not.toHaveBeenCalled();
    });

    it("a connected publisher proves the seat as well", async () => {
      await inChannel("A");
      noteVoiceRefused("UNAUTHORIZED", "");
      await settle();
      expect(voiceState.state).toBe("connected");
      expect(openMics()).toHaveLength(1);
    });

    it("during an automatic rejoin: no further attempt, no Rejoin offer", async () => {
      await inChannel("A");
      noteSignallingLost();
      const flow = rejoinVoiceAfterReconnect();
      await vi.advanceTimersByTimeAsync(1000);
      await settle();
      expect(sentOf("voice_join", "A")).toHaveLength(2);
      expect(voiceState.state).toBe("reconnecting");

      noteVoiceRefused("CHANNEL_FULL", "");
      await flow;
      await expectOverForGood(2);
      expect(showToast).toHaveBeenCalledWith(
        expect.objectContaining({ title: "This voice channel is full." }),
      );
    });

    it("a refusal that arrives between two attempts ends the recovery", async () => {
      await joinVoice("A");
      await settle();
      openPcs()[0]!.report("failed"); // before the server answered
      await settle();
      expect(sentOf("voice_join", "A")).toHaveLength(1);

      noteVoiceRefused("CHANNEL_FULL", "");
      await expectOverForGood(1);
      expect(showToast).toHaveBeenCalledTimes(1);
    });

    it("a first attempt that broke on the server does not hide the refusal of the next one", async () => {
      await joinVoice("A");
      await settle();
      // Not certain to answer the join: a session with a seat can get it too.
      noteVoiceRefused("WEBRTC_ERROR", "WebRTC operation failed");
      openPcs()[0]!.report("failed");
      await vi.advanceTimersByTimeAsync(1000);
      await settle();
      expect(sentOf("voice_join", "A")).toHaveLength(2);

      noteVoiceRefused("CHANNEL_FULL", "");
      await expectOverForGood(2);
      expect(showToast).toHaveBeenCalledTimes(1);
    });

    it("the late refusal of an older join leaves the newer session alone", async () => {
      await joinVoice("A");
      await settle();
      await joinVoice("B"); // before A was answered
      await settle();
      expect(sentOf("voice_join")).toHaveLength(2);

      noteVoiceRefused("CHANNEL_FULL", ""); // A's answer
      await settle();
      expect(voiceState.state).toBe("connecting");
      expect(voiceState.channelId).toBe("B");
      expect(openMics()).toHaveLength(1);
      expect(showToast).not.toHaveBeenCalled();

      noteVoiceRefused("UNAUTHORIZED", ""); // B's own answer
      await expectOverForGood(2);
      expect(showToast).toHaveBeenCalledTimes(1);
    });

    it("the late refusal of a join of the same channel that was left does not end the new one", async () => {
      await joinVoice("A");
      await settle();
      await leaveVoice();
      await joinVoice("A");
      await settle();

      noteVoiceRefused("CHANNEL_FULL", "");
      await settle();
      expect(voiceState.state).toBe("connecting");
      noteVoiceSeated("A");
      publisherConnects();
      expect(voiceState.state).toBe("connected");
      expect(showToast).not.toHaveBeenCalled();
    });

    it("a join whose socket is gone is not answered any more: the next answer is the rejoin's", async () => {
      await joinVoice("A");
      await settle();
      noteSignallingLost(); // no answer came on that socket
      void rejoinVoiceAfterReconnect();
      await vi.advanceTimersByTimeAsync(1000);
      await settle();
      expect(sentOf("voice_join", "A")).toHaveLength(2);

      noteVoiceRefused("CHANNEL_FULL", "");
      await expectOverForGood(2);
    });

    it("the rate limit of another request is no answer to the join", async () => {
      await joinVoice("A");
      await settle();
      noteVoiceRefused("RATE_LIMITED", "Rate limited: voice_stats");
      noteVoiceRefused("CHANNEL_FULL", "");
      await expectOverForGood(1);
    });

    it("without a voice session the codes do nothing", async () => {
      noteVoiceRefused("UNAUTHORIZED", "");
      await settle();
      expect(voiceState.state).toBe("disconnected");
      expect(showToast).not.toHaveBeenCalled();
    });
  });
});
