import { describe, it, expect } from "vitest";
import { isJoinRefusal, joinRefusalText, voiceErrorText } from "../webrtc/voiceErrorText";

describe("voiceErrorText", () => {
  it("maps known device errors to catalog text, not the adapter message", () => {
    expect(voiceErrorText({ type: "permission_denied", message: "NotAllowedError" })).toBe(
      "Microphone access denied. Please allow microphone in browser settings.",
    );
    expect(voiceErrorText({ type: "device_not_found", message: "raw" })).toBe(
      "No microphone found. Please connect a microphone.",
    );
    expect(voiceErrorText({ type: "device_in_use", message: "raw" })).toBe(
      "Microphone is being used by another app.",
    );
  });

  it("wraps opaque adapter messages in a translated sentence", () => {
    expect(voiceErrorText({ type: "unknown", message: "boom" })).toBe("Audio device error: boom");
    expect(voiceErrorText({ type: "ice_failed", message: "boom" })).toBe("Voice error: boom");
  });
});

describe("joinRefusalText", () => {
  it("has a sentence of its own for each final answer", () => {
    expect(joinRefusalText("CHANNEL_FULL")).toBe("This voice channel is full.");
    expect(joinRefusalText("UNAUTHORIZED")).toBe(
      "You don't have permission to join this voice channel.",
    );
    expect(joinRefusalText("CHANNEL_NOT_FOUND")).toBe("This voice channel no longer exists.");
  });

  it("only the final answers count as a refusal", () => {
    expect(isJoinRefusal("CHANNEL_FULL")).toBe(true);
    for (const code of ["RATE_LIMITED", "INTERNAL_ERROR", "WEBRTC_ERROR", "toString"]) {
      expect(isJoinRefusal(code)).toBe(false);
    }
  });

  it("a call that cannot be joined gives no reason", () => {
    expect(joinRefusalText("JOIN_REFUSED")).toBe("You can't join this call.");
  });
});
