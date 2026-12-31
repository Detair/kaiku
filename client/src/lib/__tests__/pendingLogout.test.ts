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

  it("a session whose sign-out was dropped while its token came is ended all the same", async () => {
    await signedOutOffline();
    vi.clearAllTimers();
    server.up = true;
    server.calls = [];
    const respond = fetchMock.getMockImplementation()!;
    fetchMock.mockImplementationOnce(async (url, init) => {
      localStorage.removeItem("kaiku:logout-pending"); // another tab finished a sign-in
      return respond(url, init);
    });
    await openPage(); // catches up through the cookie
    await vi.advanceTimersByTimeAsync(100);
    expect(server.calls).toEqual(["/auth/refresh", "/auth/logout"]);
    expect(server.alive.has("s1")).toBe(false);
  });

  describe("a sign-out in a tab that knows no session", () => {
    const announce = (oldValue: string | null, newValue: string | null) =>
      window.dispatchEvent(new StorageEvent("storage", { key: "kaiku:logout-pending", oldValue, newValue }));

    async function signedInTab() {
      const page = await openPage();
      await page.auth.getCurrentUser();
      expect(page.common.browserState.accessToken).toBe(tokenOf("s1"));
      return page;
    }

    it("signs this tab out too and names its session to the server", async () => {
      for (const confirmed of [false, true]) {
        server.alive = new Set(["s1"]);
        localStorage.removeItem("kaiku:skip-session-restore");
        const page = await signedInTab();
        page.common.setSessionRestoreBlocked(true);
        if (!confirmed) page.common.addPendingLogout("?");
        announce(null, '["?"]');
        expect(page.common.browserState.accessToken).toBeNull();
        expect(page.common.pendingLogouts()).toContain("s1");
        await vi.advanceTimersByTimeAsync(5_000);
        expect(server.alive.has("s1")).toBe(false);
        expect(page.common.pendingLogouts()).toEqual([]);
      }
    });

    it("spares a sign-in finished since, and counts only when it is new", async () => {
      const page = await signedInTab();
      announce(null, '["?"]'); // the list is empty again and nothing is blocked
      expect(page.common.browserState.accessToken).toBe(tokenOf("s1"));
      page.common.addPendingLogout("?");
      announce('["?"]', '["?","s9"]');
      expect(page.common.browserState.accessToken).toBe(tokenOf("s1"));
      expect(page.common.pendingLogouts()).toEqual(["?"]);
    });
  });

  describe("an old refresh that ends after a new sign-in", () => {
    const late = (status: number, json: () => Promise<unknown>) => ({ ...answer(status), json });
    it.each<[string, (signIn: () => void) => Promise<ReturnType<typeof answer>>]>([
      ["fails", async (signIn) => (signIn(), Promise.reject(new TypeError("Failed to fetch")))],
      ["is refused", async (signIn) => late(401, async () => (signIn(), { error: "SESSION_REUSED" }))],
      ["is refused for good", async (signIn) => late(403, async () => (signIn(), { error: "OTHER" }))],
      ["breaks off", async (signIn) => late(200, async () => (signIn(), Promise.reject(new SyntaxError("cut off"))))],
      ["is empty", async (signIn) => late(200, async () => (signIn(), {}))],
    ])("changes nothing when it %s", async (_how, respond) => {
      const page = await openPage();
      await page.auth.getCurrentUser();
      const ended = vi.fn();
      window.addEventListener("kaiku:session-ended", ended);
      let timer: unknown;
      fetchMock.mockImplementationOnce(() =>
        respond(() => {
          page.common.setBrowserToken("https://kaiku.test", tokenOf("s2"), 900);
          page.common.scheduleTokenRefresh();
          timer = page.common.browserState.refreshTimer;
        }),
      );
      expect(await page.common.refreshAccessToken()).toBe(true);
      expect(page.common.browserState.accessToken).toBe(tokenOf("s2"));
      expect(page.common.browserState.refreshTimer).toBe(timer);
      expect(page.common.hasSessionHint()).toBe(true);
      expect(page.common.wasRefreshUnanswered()).toBe(false);
      expect(ended).not.toHaveBeenCalled();
      window.removeEventListener("kaiku:session-ended", ended);
    });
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

describe("tabs that share one cookie", () => {
  /** The refresh cookie; an answer replaces it when it arrives, not when it is sent. */
  let jar: { sid: string; turn: number };
  /** The turn of each living session's cookie; an older one ends the session. */
  let alive: Map<string, number>;
  let bearers: string[];
  const ms = { "/auth/refresh": 500, "/auth/me": 300, collect: 200 };
  const after = (delay: number) => new Promise<void>((resolve) => setTimeout(resolve, delay));

  const respond = async (url: string, init?: RequestInit) => {
    const path = new URL(url).pathname;
    const bearer = new Headers(init?.headers).get("Authorization");
    const sid = [...alive.keys()].find((id) => bearer === `Bearer ${tokenOf(id)}`);
    if (path === "/auth/refresh") {
      const { sid: owner, turn } = jar;
      const known = alive.get(owner) === turn;
      if (known) alive.set(owner, turn + 1);
      await after(ms["/auth/refresh"]);
      if (!known) return answer(401, { error: "INVALID_TOKEN" });
      jar = { sid: owner, turn: turn + 1 };
      return answer(200, { access_token: tokenOf(owner), expires_in: 900 });
    }
    if (path.endsWith("/collect") || path.endsWith("/totp")) {
      alive.set("s2", 0);
      await after(ms.collect);
      jar = { sid: "s2", turn: 0 };
      return answer(200, { access_token: tokenOf("s2"), expires_in: 900, setup_required: false });
    }
    if (path === "/auth/logout") {
      bearers.push(bearer ?? "");
      if (sid) alive.delete(sid);
      return answer(sid ? 200 : 401);
    }
    await after(ms["/auth/me"]);
    return sid ? answer(200, { id: sid, username: "anna" }) : answer(401);
  };

  beforeEach(() => {
    vi.useFakeTimers();
    localStorage.clear();
    vi.stubGlobal("fetch", vi.fn(respond));
    let last: Promise<unknown> = Promise.resolve();
    const request = (_name: string, run: () => Promise<unknown>) => {
      const mine = last.then(run);
      last = mine.catch(() => undefined);
      return mine;
    };
    Object.defineProperty(navigator, "locks", { configurable: true, value: { request } });
    jar = { sid: "s1", turn: 0 };
    alive = new Map([["s1", 0]]);
    bearers = [];
    // Nothing is restored: every tab starts without a token.
    localStorage.setItem("kaiku:skip-session-restore", "1");
  });

  afterEach(() => {
    vi.clearAllTimers();
    vi.useRealTimers();
    vi.unstubAllGlobals();
    Reflect.deleteProperty(navigator, "locks");
  });

  async function openTab() {
    const page = await openPage();
    const attempts = await import("../tauri/loginAttempts");
    page.common.browserState.serverUrl = "https://kaiku.test";
    return { ...page, attempts };
  }

  it.each([0, 100, 400])("a sign-in started %i ms into another tab's catching up keeps its cookie", async (delay) => {
    const first = await openTab();
    const second = await openTab();
    first.common.addPendingLogout("s1"); // signed out while the server was away
    const { settlePendingLogout } = await import("../tauri/pendingLogout");
    const settled = settlePendingLogout();
    await vi.advanceTimersByTimeAsync(delay);
    const signingIn = second.attempts.collectAttempt("a1");
    await vi.advanceTimersByTimeAsync(10_000);
    await settled;

    expect((await signingIn).user.id).toBe("s2");
    expect(jar.sid).toBe("s2");
    expect(alive.get("s2")).toBe(jar.turn);
    expect(alive.has("s1")).toBe(false);
    expect(second.common.browserState.accessToken).toBe(tokenOf("s2"));
  });

  it.each([50, 250, 450])("a sign-out without a session, %i ms into a sign-in, does not end it", async (delay) => {
    const signing = await openTab();
    const other = await openTab();
    const signingIn = signing.attempts.attemptTotp("a1", "123456");
    await vi.advanceTimersByTimeAsync(delay);
    const out = other.auth.logout().catch(() => undefined);
    await vi.advanceTimersByTimeAsync(60_000);
    await out;

    expect((await signingIn).user.id).toBe("s2");
    expect(alive.has("s2")).toBe(true);
    expect(jar.sid).toBe("s2");
    expect(bearers).toEqual([]);
    expect(signing.common.isLogoutPending()).toBe(false);
  });

  it("a sign-in reports its own failure and lets the next tab go on", async () => {
    const page = await openTab();
    const failed = expect(
      page.common.finishBrowserSignIn(() => Promise.reject(new Error("wrong code"))),
    ).rejects.toThrow("wrong code");
    await failed;
    expect(await page.common.finishBrowserSignIn(async () => "next")).toBe("next");
  });

  it("a sign-in goes on without a lock the browser refuses", async () => {
    const page = await openTab();
    const request = () => Promise.reject(new DOMException("no", "SecurityError"));
    Object.defineProperty(navigator, "locks", { configurable: true, value: { request } });
    const finish = vi.fn(async () => "done");
    expect(await page.common.finishBrowserSignIn(finish)).toBe("done");
    expect(finish).toHaveBeenCalledTimes(1);
  });
});
