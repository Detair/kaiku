import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

/** The server: one session by cookie, reachable or not. */
const server = { up: true, cookie: true, calls: [] as string[] };

function answer(status: number, body: unknown = {}) {
  return {
    ok: status >= 200 && status < 300,
    status,
    statusText: "",
    headers: new Headers(),
    json: async () => body,
    text: async () => JSON.stringify(body),
  };
}

const fetchMock = vi.fn(async (url: string, init?: RequestInit) => {
  const path = new URL(url, "https://kaiku.test").pathname;
  if (!server.up) throw new TypeError("Failed to fetch");
  server.calls.push(path);
  if (path === "/auth/refresh") {
    return server.cookie
      ? answer(200, { access_token: "from-cookie", expires_in: 900 })
      : answer(401, { error: "INVALID_TOKEN" });
  }
  const bearer = new Headers(init?.headers).get("Authorization");
  if (path === "/auth/logout") {
    if (!bearer) return answer(401);
    server.cookie = false;
    return answer(200);
  }
  if (path === "/auth/me") return bearer ? answer(200, { id: "u1", username: "anna" }) : answer(401);
  return answer(404);
});

/** Open the page: fresh modules, the same localStorage. */
async function openPage() {
  vi.resetModules();
  const common = await import("../tauri/common");
  const auth = await import("../tauri/auth");
  return { common, auth };
}

describe("sign-out while the server is unreachable", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    localStorage.clear();
    vi.stubGlobal("fetch", fetchMock);
    server.up = true;
    server.cookie = true;
    server.calls = [];
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
    vi.unstubAllGlobals();
  });

  async function signedOutOffline() {
    const page = await openPage();
    expect((await page.auth.getCurrentUser()).user?.id).toBe("u1");
    server.up = false;
    await expect(page.auth.logout()).rejects.toMatchObject({ name: "LogoutPendingError" });
    expect(page.common.browserState.accessToken).toBeNull();
    return page;
  }

  it("ends the session on the server as soon as it answers", async () => {
    const page = await signedOutOffline();
    expect(server.cookie).toBe(true);

    server.up = true;
    await vi.advanceTimersByTimeAsync(2_000);

    expect(server.cookie).toBe(false);
    expect(page.common.isLogoutPending()).toBe(false);
  });

  it("does not bring the account back when the page is opened again", async () => {
    await signedOutOffline();
    vi.clearAllTimers(); // the page is closed

    server.up = true;
    const page = await openPage();
    expect((await page.auth.getCurrentUser()).user).toBeNull();
    await vi.advanceTimersByTimeAsync(100);

    expect(page.common.browserState.accessToken).toBeNull();
    expect(server.cookie).toBe(false);
    expect(page.common.isLogoutPending()).toBe(false);
  });

  it("stays signed out while the server is still away after a reload", async () => {
    await signedOutOffline();
    vi.clearAllTimers();

    const page = await openPage();
    expect(await page.auth.getCurrentUser()).toEqual({ user: null, error_reason: null });
    server.up = true;
    expect((await page.auth.getCurrentUser()).user).toBeNull();
    await vi.advanceTimersByTimeAsync(5_000);
    expect(server.cookie).toBe(false);
  });

  it("leaves a new sign-in alone", async () => {
    const page = await signedOutOffline();
    page.common.setBrowserToken("https://kaiku.test", "new-session", 900);
    server.up = true;
    server.calls = [];
    await vi.advanceTimersByTimeAsync(2_000);

    // Only the old session's own token is used, never the (new) cookie.
    expect(server.calls).toEqual(["/auth/logout"]);
    const init = fetchMock.mock.calls[fetchMock.mock.calls.length - 1]?.[1];
    expect(init?.credentials).toBe("omit");
    expect(new Headers(init?.headers).get("Authorization")).toBe("Bearer from-cookie");
    expect(page.common.browserState.accessToken).toBe("new-session");
  });

  it("a sign-out that reaches the server leaves nothing pending", async () => {
    const page = await openPage();
    await page.auth.getCurrentUser();
    await page.auth.logout();
    expect(server.cookie).toBe(false);
    expect(page.common.isLogoutPending()).toBe(false);
  });

  it("a tab whose session is over does not sign out another tab's new one", async () => {
    const page = await openPage();
    await page.auth.getCurrentUser();
    page.common.endBrowserSession("revoked");
    server.calls = [];

    await page.auth.logout();

    expect(server.calls).toEqual([]);
    expect(server.cookie).toBe(true);
  });

  it("signs out through the cookie when only the access token is missing", async () => {
    const page = await openPage();
    await page.auth.getCurrentUser();
    page.common.clearBrowserTokens(); // not told by the server: the session lives

    await page.auth.logout();

    expect(server.cookie).toBe(false);
    expect(page.common.isLogoutPending()).toBe(false);
  });

  it("keeps such a sign-out pending while the server is away", async () => {
    const page = await openPage();
    await page.auth.getCurrentUser();
    page.common.clearBrowserTokens();
    server.up = false;

    await expect(page.auth.logout()).rejects.toMatchObject({ name: "LogoutPendingError" });
    expect(page.common.isLogoutPending()).toBe(true);

    server.up = true;
    await vi.advanceTimersByTimeAsync(5_000);
    expect(server.cookie).toBe(false);
  });

  it("a reload during a server restart keeps waiting for the session", async () => {
    await (await openPage()).auth.getCurrentUser();
    vi.clearAllTimers();
    server.up = false;

    const page = await openPage();
    expect(await page.auth.getCurrentUser()).toEqual({ user: null, error_reason: "network_error" });
    server.up = true;
    expect((await page.auth.getCurrentUser()).user?.id).toBe("u1");
  });

  it("a first visit without a session shows the sign-in form", async () => {
    server.up = false;
    const page = await openPage();
    expect(await page.auth.getCurrentUser()).toEqual({ user: null, error_reason: null });
  });
});
