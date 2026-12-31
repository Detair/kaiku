// Flash r3 p1 #3: the pre-session server is never the desktop app's own
// origin (tauri://localhost, http://tauri.localhost) or a non-http(s) URL.
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";

const tauriMode = vi.hoisted(() => ({ on: false }));
vi.mock("@tauri-apps/api/core", async (orig) => ({ ...(await orig<object>()), isTauri: () => tauriMode.on }));

async function load() {
  vi.resetModules();
  return import("../signInServer");
}

beforeEach(() => {
  sessionStorage.clear();
  vi.stubEnv("VITE_SERVER_URL", "");
});
afterEach(() => {
  vi.unstubAllEnvs();
  tauriMode.on = false;
});

describe("signInServer", () => {
  it("the desktop never falls back to its own window origin", async () => {
    tauriMode.on = true;
    const { signInServer } = await load();
    expect(signInServer()).toBe("");
  });

  it("the desktop's own origin is never taken as a choice", async () => {
    tauriMode.on = true;
    const { setSignInServer, signInServer } = await load();
    setSignInServer("http://tauri.localhost");
    setSignInServer("tauri://localhost");
    expect(signInServer()).toBe("");
    setSignInServer("https://chat.example.com/");
    expect(signInServer()).toBe("https://chat.example.com");
  });

  it("the desktop ignores a remembered or configured server without https", async () => {
    tauriMode.on = true;
    localStorage.setItem("kaiku:last-server", "http://192.168.1.20:8080");
    vi.stubEnv("VITE_SERVER_URL", "http://chat.example.com");
    const { chooseServer, initialServer, lastServer, setSignInServer, signInServer } = await load();
    expect(lastServer()).toBe("");
    expect(initialServer()).toBe("");
    setSignInServer("http://chat.example.com");
    chooseServer("http://chat.example.com");
    expect(signInServer()).toBe("");
    expect(localStorage.getItem("kaiku:last-server")).toBe("http://192.168.1.20:8080");

    localStorage.setItem("kaiku:last-server", "http://localhost:8080");
    expect(initialServer()).toBe("http://localhost:8080");
    localStorage.removeItem("kaiku:last-server");
  });

  it("the browser falls back to its http(s) origin", async () => {
    const { signInServer } = await load();
    expect(signInServer()).toBe(window.location.origin);
  });

  it("the browser takes the build default before the transport's address when not signed in", async () => {
    vi.stubEnv("VITE_SERVER_URL", "https://default.example/");
    const { signInServer } = await load();
    expect(signInServer()).toBe("https://default.example");
    // A session keeps its own server.
    expect(signInServer(true)).toBe(window.location.origin);
  });
});
