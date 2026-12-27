import { describe, it, expect } from "vitest";
import { isThrottledTick, voiceLevel } from "../voiceGate";

/** A tone whose loudness (RMS) is `dbfs`. */
function tone(dbfs: number): Float32Array {
  const peak = Math.SQRT2 * 10 ** (dbfs / 20);
  return Float32Array.from({ length: 2048 }, (_, i) => peak * Math.sin((2 * Math.PI * 32 * i) / 2048));
}

const DEFAULT_THRESHOLD = 0.5;

describe("voiceLevel", () => {
  it.each([-18, -23, -30, -40])("speech at %d dBFS opens the gate at the default setting", (db) => {
    expect(voiceLevel(tone(db))).toBeGreaterThan(DEFAULT_THRESHOLD);
  });

  it.each([-55, -65, -90])("background at %d dBFS keeps it closed", (db) => {
    expect(voiceLevel(tone(db))).toBeLessThan(DEFAULT_THRESHOLD);
  });

  it("stays on the 0-1 scale of the setting", () => {
    expect(voiceLevel(new Float32Array(2048))).toBe(0);
    expect(voiceLevel(new Float32Array(0))).toBe(0);
    expect(voiceLevel(new Float32Array(2048).fill(1))).toBe(1);
  });
});

describe("isThrottledTick", () => {
  it("tells a slowed page from ordinary jitter", () => {
    expect(isThrottledTick(75)).toBe(false);
    expect(isThrottledTick(250)).toBe(false);
    expect(isThrottledTick(1000)).toBe(true);
  });
});
