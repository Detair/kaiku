/**
 * Loudness for the browser's voice gate and speaking indicator.
 *
 * The level is the loudness (RMS) of the microphone signal in dBFS, mapped to
 * the 0-1 scale of the "voice activity" setting: its default 0.5 is -48 dBFS,
 * which lies below normal speech and above the noise floor of a microphone
 * with the browser's noise suppression.
 */
const FLOOR_DBFS = -78;
const RANGE_DB = 60;

/** Level of one block of samples (-1..1) on the 0-1 scale of the setting. */
export function voiceLevel(samples: Float32Array): number {
  let sum = 0;
  for (const s of samples) sum += s * s;
  if (samples.length === 0 || sum === 0) return 0;
  const dbfs = 10 * Math.log10(sum / samples.length);
  return Math.min(1, Math.max(0, (dbfs - FLOOR_DBFS) / RANGE_DB));
}

/**
 * Browsers slow the timers of a page nobody sees (a full-screen game in front
 * of it) to about one per second. Measuring that rarely would cut words off,
 * so the gate stays open while the ticks come this far apart.
 */
export const GATE_TICK_MS = 75;
const SLOW_TICK_MS = 500;

export function isThrottledTick(sinceLastTickMs: number): boolean {
  return sinceLastTickMs >= SLOW_TICK_MS;
}
