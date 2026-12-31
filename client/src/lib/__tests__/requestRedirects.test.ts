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
      // In the options of the very call, not somewhere near it.
      const call = callAt(source, match.index);
      calls.push(file);
      expect(call, `${file}: ${call.slice(0, 80)}`).toContain('redirect: "error"');
    }
  }
  expect(calls.length).toBeGreaterThan(15);
});

/** The upload of a file: only XMLHttpRequest reports its progress (see there). */
const XHR_UPLOADS = ["/tauri/messages.ts"];

it("nothing but the upload with a progress bar goes around fetch", () => {
  const users = Object.entries(sources)
    .filter(([file]) => !file.includes("__tests__"))
    .flatMap(([file, source]) => [...source.matchAll(/new XMLHttpRequest\b/g)].map(() => file));
  expect(users).toHaveLength(XHR_UPLOADS.length);
  for (const [i, file] of users.entries()) expect(file.endsWith(XHR_UPLOADS[i]), file).toBe(true);
});
