import { afterEach, describe, expect, it, vi } from "vitest";

const tauriMode = vi.hoisted(() => ({ on: false }));
vi.mock("@tauri-apps/api/core", async (orig) => ({ ...(await orig<object>()), isTauri: () => tauriMode.on }));

async function loadServerUrl(stored: string | null, env?: string): Promise<string> {
  vi.resetModules();
  localStorage.clear();
  if (stored) localStorage.setItem("serverUrl", stored);
  if (env) vi.stubEnv("VITE_SERVER_URL", env);
  const mod = await import("../tauri/common");
  return mod.getServerUrl();
}

describe("stored server URL in browser mode", () => {
  afterEach(() => {
    vi.unstubAllEnvs();
    localStorage.clear();
    tauriMode.on = false;
  });

  it("the desktop app takes only an address it may talk to", async () => {
    tauriMode.on = true;
    expect(await loadServerUrl("https://chat.example.com")).toBe("https://chat.example.com");
    expect(await loadServerUrl("http://localhost:8080")).toBe("http://localhost:8080");
    const nothingStored = await loadServerUrl(null);
    for (const refused of ["http://chat.example.com", "https://chat.example.com?x=1", "https://a@chat.example.com"]) {
      expect(await loadServerUrl(refused)).toBe(nothingStored);
    }
    // Also one that got in another way.
    const { browserState, getServerUrl } = await import("../tauri/common");
    browserState.serverUrl = "http://chat.example.com";
    expect(getServerUrl()).toBe("");
  });

  it("the server address never ends in a slash", async () => {
    expect(await loadServerUrl(`${window.location.origin}/`)).toBe(window.location.origin);
    tauriMode.on = true;
    expect(await loadServerUrl("https://chat.example.com/kaiku/")).toBe("https://chat.example.com/kaiku");
    const { browserState, getServerUrl } = await import("../tauri/common");
    browserState.serverUrl = "https://chat.example.com/";
    expect(getServerUrl()).toBe("https://chat.example.com");
  });

  it("ignores a stored URL from another origin", async () => {
    expect(await loadServerUrl("https://old.example.com")).toBe(window.location.origin);
  });

  it("keeps a stored URL for the current origin", async () => {
    const same = `${window.location.origin}`;
    expect(await loadServerUrl(same)).toBe(same);
  });

  it("lets VITE_SERVER_URL setups keep the stored URL", async () => {
    expect(await loadServerUrl("http://dev.example:3000", "http://dev.example:3000")).toBe(
      "http://dev.example:3000",
    );
  });
});
