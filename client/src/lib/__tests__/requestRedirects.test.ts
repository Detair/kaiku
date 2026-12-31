import { expect, it } from "vitest";

const sources = import.meta.glob("../../**/*.{ts,tsx}", { query: "?raw", import: "default", eager: true }) as Record<
  string,
  string
>;

/** Files of the app itself (sounds) and a page that shows code. */
const NO_SERVER = ["/sound/browser.ts", "/sound/ring.ts", "/pages/ThemeDemo.tsx"];

/** The text of the call that starts at `from`, up to its closing bracket. */
function callAt(source: string, from: number): string {
  let depth = 0;
  for (let i = source.indexOf("(", from); i < source.length; i += 1) {
    if (source[i] === "(") depth += 1;
    if (source[i] === ")" && (depth -= 1) === 0) return source.slice(from, i + 1);
  }
  return source.slice(from);
}

// What goes to the server (a bearer, a password, a file) is for it alone, and
// so is what comes back: an answer from another address is not taken.
it("no request to the server follows a redirect", () => {
  const calls: string[] = [];
  for (const [file, source] of Object.entries(sources)) {
    if (file.includes("__tests__") || NO_SERVER.some((f) => file.endsWith(f))) continue;
    for (const match of source.matchAll(/\bfetch\(/g)) {
      const call = callAt(source, match.index);
      // `sendHttpRequest` builds its options above the call.
      const options = call.includes(", init)") ? source.slice(0, match.index) : call;
      calls.push(file);
      expect(options, `${file}: ${call.slice(0, 80)}`).toContain('redirect: "error"');
    }
  }
  expect(calls.length).toBeGreaterThan(15);
});
