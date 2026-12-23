/** The refusal for a person who owns servers keeps its list, in the browser and on the desktop. */
import { describe, it, expect, vi, beforeEach } from "vitest";

const tauriMode = vi.hoisted(() => ({ on: false }));
const fetchMock = vi.hoisted(() => {
  localStorage.setItem("kaiku:skip-session-restore", "1");
  const f = vi.fn();
  globalThis.fetch = f as unknown as typeof fetch;
  return f;
});
vi.mock("@tauri-apps/api/core", async (orig) => ({
  ...(await orig<object>()),
  invoke: vi.fn(async () => null),
  isTauri: () => tauriMode.on,
}));

import { adminDeleteUser } from "../admin";
import { browserState } from "../common";

beforeEach(() => {
  fetchMock.mockReset();
  browserState.serverUrl = "https://chat.example.com";
  browserState.accessToken = "at";
  browserState.tokenServerUrl = "https://chat.example.com";
});

describe("adminDeleteUser", () => {
  it.each([["browser", false], ["desktop", true]])("%s: passes the owned servers on", async (_mode, tauri) => {
    tauriMode.on = tauri;
    const guilds = [{ id: "g1", name: "Family" }];
    fetchMock.mockResolvedValue(
      new Response(JSON.stringify({ error: "OWNS_GUILDS", message: "x", guilds }), { status: 409 }),
    );
    await expect(adminDeleteUser("u1")).rejects.toMatchObject({
      status: 409,
      code: "OWNS_GUILDS",
      details: { guilds },
    });
    expect(fetchMock.mock.lastCall?.[1]).toMatchObject({ method: "DELETE" });
  });
});
