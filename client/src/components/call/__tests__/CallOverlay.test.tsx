import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@solidjs/testing-library";

const spies = vi.hoisted(() => ({
  accept: vi.fn(async () => {}),
  selectDM: vi.fn(),
  selectHome: vi.fn(async () => {}),
  toggleMute: vi.fn(async () => {}),
}));
vi.mock("@/lib/sound/ring", () => ({ startRinging: vi.fn(), stopRinging: vi.fn() }));
vi.mock("@/lib/tauri/common", async (orig) => ({ ...(await orig<object>()), isTauri: () => true }));
vi.mock("@/stores/call", async (orig) => ({ ...(await orig<object>()), acceptCall: spies.accept }));
vi.mock("@/stores/dms", () => ({ selectDM: spies.selectDM }));
vi.mock("@/stores/guilds", () => ({
  guildsState: { activeGuildId: "g1" },
  selectHome: spies.selectHome,
}));
vi.mock("@/stores/voice", () => ({
  voiceState: { muted: false, deafened: false },
  toggleMute: spies.toggleMute,
  toggleDeafen: vi.fn(),
}));

import CallOverlay from "../CallOverlay";
import { callConnected, receiveIncomingCall, setCallState } from "@/stores/call";
import { callNeedsOverlay, setShownConversation } from "@/stores/callOverlay";

afterEach(() => {
  cleanup();
  setCallState("currentCall", { status: "idle" });
  setShownConversation(null);
  vi.clearAllMocks();
});

describe("call overlay", () => {
  it("is needed only while the call's conversation is not on screen", () => {
    expect(callNeedsOverlay()).toBe(false);
    receiveIncomingCall("dm-1", "u2", "Anna");
    expect(callNeedsOverlay()).toBe(true);
    setShownConversation("dm-2");
    expect(callNeedsOverlay()).toBe(true);
    setShownConversation("dm-1");
    expect(callNeedsOverlay()).toBe(false);
  });

  it("names the caller and answers", () => {
    receiveIncomingCall("dm-1", "u2", "Anna");
    render(() => <CallOverlay />);
    expect(screen.getByText("Anna is calling")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Accept" }));
    expect(spies.accept).toHaveBeenCalledWith("dm-1");
  });

  it("mutes a running call and opens its conversation", () => {
    callConnected("dm-1", ["u2"]);
    render(() => <CallOverlay />);
    fireEvent.click(screen.getByRole("button", { name: "Mute" }));
    expect(spies.toggleMute).toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Open conversation" }));
    expect(spies.selectHome).toHaveBeenCalled();
    expect(spies.selectDM).toHaveBeenCalledWith("dm-1");
  });
});
