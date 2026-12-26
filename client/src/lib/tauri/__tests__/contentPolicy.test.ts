/**
 * The desktop app's content policy allows Tauri's own transport.
 *
 * Tauri sends every command as a request to `ipc://localhost` (macOS, Linux)
 * or `http://ipc.localhost` (Windows). If the policy blocks it, Tauri falls
 * back for good to a slow path that turns raw bytes, such as video frames,
 * into number arrays.
 */
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { describe, expect, it } from "vitest";

describe("desktop content policy", () => {
  const conf = JSON.parse(
    readFileSync(resolve(process.cwd(), "src-tauri/tauri.conf.json"), "utf8"),
  ) as { app: { security: { csp: string } } };
  const connect = conf.app.security.csp
    .split(";")
    .map((directive) => directive.trim().split(/\s+/))
    .find(([name]) => name === "connect-src");

  it("lets the page reach the native side on every platform", () => {
    expect(connect).toContain("ipc:");
    expect(connect).toContain("http://ipc.localhost");
  });

  it("allows no other unencrypted address", () => {
    const plain = connect?.filter((source) => /^(http|ws):/.test(source));
    expect(plain).toEqual(["http://ipc.localhost"]);
  });
});
