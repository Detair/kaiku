import { afterEach, describe, expect, it, vi } from "vitest";

const core = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", async (orig) => ({
  ...(await orig<object>()),
  isTauri: () => true,
  invoke: core.invoke,
}));

import { getServerUrl } from "../tauri/common";
import { passkeySignIn } from "../tauri/passkeys";

afterEach(() => core.invoke.mockReset());

describe("passkeySignIn (desktop)", () => {
  it("knows the server's address as soon as the sign-in is done", async () => {
    core.invoke.mockImplementation(async (command: string) =>
      command === "passkey_sign_in"
        ? { user: { id: "u" }, setup_required: true }
        : { server_url: "https://chat.example.com", access_token: "t" },
    );
    await passkeySignIn("https://chat.example.com", {
      mediation: "optional",
      signal: new AbortController().signal,
    });
    expect(getServerUrl()).toBe("https://chat.example.com");
  });

  it("ends the session when the attempt was given up while it finished", async () => {
    const ctl = new AbortController();
    core.invoke.mockImplementation(async (command: string) => {
      if (command === "passkey_sign_in") return { user: { id: "u" }, session_generation: 7 };
      if (command === "get_auth_info") ctl.abort();
      return null;
    });
    await expect(
      passkeySignIn("https://chat.example.com", { mediation: "optional", signal: ctl.signal }),
    ).rejects.toMatchObject({ code: "ABORTED" });
    expect(core.invoke).toHaveBeenCalledWith("login_attempt_discard_session", { generation: 7 });
  });
});
