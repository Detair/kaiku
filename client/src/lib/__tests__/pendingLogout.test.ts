import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

/** The server: the sessions alive and the one the refresh cookie belongs to. */
const server = {
  up: true,
  meUp: true,
  cookie: "s1",
  alive: new Set<string>(),
  calls: [] as string[],
};

const tokenOf = (sid: string) => `h.${btoa(JSON.stringify({ sid }))}.sig`;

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
    return server.alive.has(server.cookie)
      ? answer(200, { access_token: tokenOf(server.cookie), expires_in: 900 })
      : answer(401, { error: "INVALID_TOKEN" });
  }
  const bearer = new Headers(init?.headers).get("Authorization");
  const sid = [...server.alive].find((id) => bearer === `Bearer ${tokenOf(id)}`);
  if (path === "/auth/logout") {
    if (!sid) return answer(401);
    server.alive.delete(sid);
    // Like the real one: a cookie that comes along ends its session too.
    if (init?.credentials !== "omit") server.alive.delete(server.cookie);
    return answer(200);
  }
  if (path.endsWith("/collect")) {
    server.alive.add("s2");
    server.cookie = "s2";
    return answer(200, { access_token: tokenOf("s2"), expires_in: 900, setup_required: false });
  }
  if (path === "/auth/me") {
    if (!server.meUp) return answer(503);
    return sid ? answer(200, { id: "u1", username: "anna" }) : answer(401);
  }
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
    localStorage.removeItem("kaiku:skip-session-restore"); // set for every test file
    vi.stubGlobal("fetch", fetchMock);
    server.up = true;
    server.meUp = true;
    server.cookie = "s1";
    server.alive = new Set(["s1"]);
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
    expect(server.alive.has("s1")).toBe(true);

    server.up = true;
    await vi.advanceTimersByTimeAsync(2_000);

    expect(server.alive.has("s1")).toBe(false);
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
    expect(server.alive.has("s1")).toBe(false);
    expect(page.common.isLogoutPending()).toBe(false);
  });

  it("stays signed out while the server is still away after a reload", async () => {
    await signedOutOffline();
    vi.clearAllTimers();

    const page = await openPage();
    expect(await page.auth.getCurrentUser()).toEqual({ user: null, error_reason: "logout_pending" });
    server.up = true;
    expect((await page.auth.getCurrentUser()).user).toBeNull();
    await vi.advanceTimersByTimeAsync(5_000);
    expect(server.alive.has("s1")).toBe(false);
  });

  it("ends the session before it answers who is signed in", async () => {
    await signedOutOffline();
    vi.clearAllTimers();
    server.up = true;

    const page = await openPage();
    expect(await page.auth.getCurrentUser()).toEqual({ user: null, error_reason: null });
    expect(server.alive.has("s1")).toBe(false);
  });

  it("a sign-in that was only started restores nothing, a finished one does", async () => {
    const page = await openPage();
    await page.auth.getCurrentUser();
    await page.auth.logout();
    // The cookie would still work (say, the server lost the sign-out).
    server.alive.add("s1");
    const { useBrowserServer } = await import("../tauri/preSession");
    useBrowserServer("https://kaiku.test");
    vi.clearAllTimers();

    const again = await openPage();
    expect(await again.auth.getCurrentUser()).toEqual({ user: null, error_reason: null });
    expect(server.alive.has("s1")).toBe(true);

    server.alive = new Set(["s2"]);
    server.cookie = "s2";
    again.common.setBrowserToken("https://kaiku.test", tokenOf("s2"), 900);
    vi.clearAllTimers();
    expect((await (await openPage()).auth.getCurrentUser()).user?.id).toBe("u1");
  });

  it("leaves a new sign-in alone", async () => {
    const page = await signedOutOffline();
    server.alive.add("s2");
    server.cookie = "s2";
    page.common.setBrowserToken("https://kaiku.test", tokenOf("s2"), 900);
    server.up = true;
    server.calls = [];
    await vi.advanceTimersByTimeAsync(2_000);

    // Only the old session's own token is used, never the (new) cookie.
    expect(server.calls).toEqual(["/auth/logout"]);
    const init = fetchMock.mock.calls[fetchMock.mock.calls.length - 1]?.[1];
    expect(init?.credentials).toBe("omit");
    expect(new Headers(init?.headers).get("Authorization")).toBe(`Bearer ${tokenOf("s1")}`);
    expect(page.common.browserState.accessToken).toBe(tokenOf("s2"));
    expect([...server.alive]).toEqual(["s2"]);
  });

  it("a sign-out that reaches the server leaves nothing pending", async () => {
    const page = await openPage();
    await page.auth.getCurrentUser();
    await page.auth.logout();
    expect(server.alive.has("s1")).toBe(false);
    expect(page.common.isLogoutPending()).toBe(false);
  });

  it("a tab whose session is over does not sign out another tab's new one", async () => {
    const page = await openPage();
    await page.auth.getCurrentUser();
    page.common.endBrowserSession("revoked");
    server.calls = [];

    await page.auth.logout();

    expect(server.calls).toEqual([]);
    expect(server.alive.has("s1")).toBe(true);
  });

  it("leaving an ended session spares the sign-in of another tab, also after a request used its cookie", async () => {
    const page = await openPage();
    await page.auth.getCurrentUser();
    page.common.endBrowserSession("revoked");
    // Another tab signed in; a request of this tab renews through the shared cookie.
    server.alive = new Set(["s2"]);
    server.cookie = "s2";
    await page.common.refreshAccessToken();
    server.calls = [];

    page.auth.forgetEndedSession();

    expect(page.common.browserState.accessToken).toBeNull();
    expect(server.calls).toEqual([]);
    expect([...server.alive]).toEqual(["s2"]);
  });

  it("signs out through the cookie when only the access token is missing", async () => {
    const page = await openPage();
    await page.auth.getCurrentUser();
    page.common.clearBrowserTokens(); // not told by the server: the session lives

    await page.auth.logout();

    expect(server.alive.has("s1")).toBe(false);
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
    expect(server.alive.has("s1")).toBe(false);
  });

  it("signing out never ends a newer sign-in of another tab", async () => {
    const page = await openPage();
    await page.auth.getCurrentUser();
    server.alive.add("s2");
    server.cookie = "s2";

    await page.auth.logout();

    expect([...server.alive]).toEqual(["s2"]);
  });

  it("a sign-out repeated through the cookie spares a sign-in that replaced it", async () => {
    await signedOutOffline();
    vi.clearAllTimers();
    // Another tab signed in, but has not dropped the marker yet.
    server.alive.add("s2");
    server.cookie = "s2";
    server.up = true;

    const page = await openPage();
    await vi.advanceTimersByTimeAsync(100);

    expect(server.alive.has("s2")).toBe(true);
    expect(page.common.isLogoutPending()).toBe(false);
  });

  it("a late confirmation leaves a newer sign-out pending", async () => {
    const page = await signedOutOffline();
    page.common.addPendingLogout("s2"); // signed in and out in another tab
    server.alive.add("s2");
    server.cookie = "none";
    server.up = true;
    fetchMock.mockImplementationOnce(async () => {
      server.up = false;
      server.alive.delete("s1");
      return answer(200);
    });

    await vi.advanceTimersByTimeAsync(2_000);

    expect(page.common.pendingLogouts()).toEqual(["s2"]);
  });

  it("a sign-out that does not know its session spares a sign-in finishing in another tab", async () => {
    // Tab 1 never got a token (the server is away) and signs out.
    server.up = false;
    const first = await openPage();
    await first.auth.getCurrentUser();
    await expect(first.auth.logout()).rejects.toMatchObject({ name: "LogoutPendingError" });
    expect(first.common.pendingLogouts()).toEqual(["?"]);

    // Tab 2 signs in; its new cookie is there, its profile is not yet.
    const second = await openPage();
    const { collectAttempt } = await import("../tauri/loginAttempts");
    server.up = true;
    let profile!: () => void;
    const loaded = new Promise<void>((resolve) => (profile = resolve));
    const respond = fetchMock.getMockImplementation()!;
    fetchMock.mockImplementation(async (url, init) => {
      if (url.endsWith("/auth/me")) await loaded;
      return respond(url, init);
    });
    try {
      const signingIn = collectAttempt("a1");
      // Tab 1 repeats its sign-out meanwhile.
      await vi.advanceTimersByTimeAsync(60_000);
      expect([...server.alive]).toContain("s2");
      profile();
      expect((await signingIn).user.id).toBe("u1");
    } finally {
      fetchMock.mockImplementation(respond);
    }
    expect(second.common.browserState.accessToken).toBe(tokenOf("s2"));
    expect([...server.alive]).toContain("s2");
  });

  it("starting to finish a sign-in keeps the restore block and known sign-outs", async () => {
    const { common } = await openPage();
    common.setSessionRestoreBlocked(true);
    common.addPendingLogout("s1");
    common.addPendingLogout("?");
    common.dropUnknownLogout();
    expect(common.pendingLogouts()).toEqual(["s1"]);
    expect(common.isSessionRestoreBlocked()).toBe(true);
  });

  it("a token that arrives after such a sign-out was dropped ends nothing", async () => {
    server.up = false;
    const page = await openPage();
    await page.auth.getCurrentUser();
    await expect(page.auth.logout()).rejects.toMatchObject({ name: "LogoutPendingError" });
    server.up = true;
    fetchMock.mockImplementationOnce(async () => {
      page.common.dropUnknownLogout(); // another tab finishes a sign-in now
      return answer(200, { access_token: tokenOf("s1"), expires_in: 900 });
    });
    await vi.advanceTimersByTimeAsync(60_000);
    expect(server.calls).not.toContain("/auth/logout");
    expect(server.alive.has("s1")).toBe(true);
  });

  it("without a token nothing is restored while the browser is signed out", async () => {
    const page = await openPage();
    await page.auth.getCurrentUser();
    await page.auth.logout();
    server.alive.add("s1"); // say, the server lost the sign-out
    server.calls = [];

    expect(await page.common.refreshAccessToken()).toBe(false);
    await expect(page.common.httpRequest("GET", "/auth/me")).rejects.toMatchObject({ status: 401 });

    expect(server.calls).toEqual(["/auth/me"]);
    expect(page.common.browserState.accessToken).toBeNull();
  });

  it("an answer that arrives after a sign-out in another tab is thrown away", async () => {
    fetchMock.mockImplementationOnce(async () => {
      // The other tab signed out, and the server has confirmed it already.
      localStorage.setItem("kaiku:skip-session-restore", "1");
      return answer(200, { access_token: tokenOf("s1"), expires_in: 900 });
    });
    const page = await openPage();
    expect(await page.common.refreshAccessToken()).toBe(false);
    expect(page.common.browserState.accessToken).toBeNull();
  });

  it("a late refresh does not replace the session somebody signed in to meanwhile", async () => {
    let respond!: () => void;
    fetchMock.mockImplementationOnce(
      () =>
        new Promise((resolve) => {
          respond = () => resolve(answer(200, { access_token: tokenOf("s1"), expires_in: 900 }));
        }),
    );
    const page = await openPage(); // starts the refresh
    page.common.setBrowserToken("https://kaiku.test", tokenOf("s2"), 900);
    respond();
    await page.common.refreshAccessToken();
    expect(page.common.browserState.accessToken).toBe(tokenOf("s2"));
  });

  it("another tab's sign-out counts even if the server has confirmed it by now", async () => {
    for (const values of [
      { oldValue: null, newValue: '["s1"]' },
      { oldValue: '["s1"]', newValue: null },
    ]) {
      const page = await openPage();
      page.common.setBrowserToken("https://kaiku.test", tokenOf("s1"), 900);
      expect(page.common.pendingLogouts()).toEqual([]);
      window.dispatchEvent(new StorageEvent("storage", { key: "kaiku:logout-pending", ...values }));
      expect(page.common.browserState.accessToken).toBeNull();
      expect(page.common.wasSessionRefused()).toBe(true);
    }
  });

  it("another session's sign-out leaves this tab alone", async () => {
    const page = await openPage();
    page.common.setBrowserToken("https://kaiku.test", tokenOf("s1"), 900);
    window.dispatchEvent(
      new StorageEvent("storage", { key: "kaiku:logout-pending", oldValue: '["s2","?"]', newValue: '["s2"]' }),
    );
    expect(page.common.browserState.accessToken).toBe(tokenOf("s1"));
  });

  it("another open tab stops using the session and ends it", async () => {
    const page = await openPage();
    await page.auth.getCurrentUser();
    page.common.addPendingLogout("s1"); // signed out in a tab that is closed now
    window.dispatchEvent(new StorageEvent("storage", { key: "kaiku:logout-pending" }));

    expect(page.common.browserState.accessToken).toBeNull();
    await vi.advanceTimersByTimeAsync(2_000);
    expect(server.alive.has("s1")).toBe(false);
    expect(page.common.isLogoutPending()).toBe(false);
  });

  it("does not keep the user waiting for a server that hangs", async () => {
    const page = await openPage();
    await page.auth.getCurrentUser();
    fetchMock.mockImplementationOnce(() => new Promise(() => {}));
    const out = expect(page.auth.logout()).rejects.toMatchObject({ name: "LogoutPendingError" });
    expect(page.common.browserState.accessToken).toBeNull();
    await vi.advanceTimersByTimeAsync(3_000);
    await out;
  });

  it("a profile that does not arrive keeps waiting for the session", async () => {
    server.meUp = false;
    const page = await openPage();
    expect(await page.auth.getCurrentUser()).toEqual({ user: null, error_reason: "network_error" });
    server.meUp = true;
    expect((await page.auth.getCurrentUser()).user?.id).toBe("u1");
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
