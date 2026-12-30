/**
 * Browser: a sign-out the server has not confirmed yet.
 *
 * The page cannot delete the HttpOnly refresh cookie, so while the server is
 * unreachable the session lives on. A marker in `localStorage` keeps this
 * browser from restoring it (`isLogoutPending`, checked by the refresh), and
 * the sign-out is repeated here until the server has ended the session, also
 * after a reload. A new sign-in replaces the cookie and drops the marker.
 */

import {
  browserState,
  isLogoutPending,
  isTauri,
  REFRESH_TIMEOUT_MS,
  setLogoutPending,
  withRefreshLock,
} from "./common";

/** Waits between attempts; the last one repeats. */
const RETRY_DELAYS_MS = [2_000, 5_000, 10_000, 30_000];

/** The signed-out session's own token, while this page still knows it. */
let held: { base: string; token: string } | null = null;
let timer: ReturnType<typeof setTimeout> | null = null;
let attempt = 0;
let running: Promise<void> | null = null;

/** The server could not be told about the sign-out; it is being repeated. */
export class LogoutPendingError extends Error {
  constructor(cause: unknown) {
    super("Server logout pending", { cause });
    this.name = "LogoutPendingError";
  }
}

/** Remember an unconfirmed sign-out and keep trying. */
export function holdLogout(base: string, token: string): void {
  held = { base, token };
  setLogoutPending(true);
  attempt = 0;
  schedule();
}

/** Repeat a pending sign-out now (page load, back online). Never rejects. */
export function settlePendingLogout(): Promise<void> {
  if (isTauri() || (!held && !isLogoutPending())) return Promise.resolve();
  running ??= settle().finally(() => {
    running = null;
  });
  return running;
}

async function settle(): Promise<void> {
  if (timer) clearTimeout(timer);
  timer = null;
  let done = false;
  try {
    done = await tryOnce();
  } catch (err) {
    console.warn("[Auth] Pending sign-out not delivered:", err instanceof Error ? err.message : err);
  }
  if (done) {
    held = null;
    attempt = 0;
    window.removeEventListener("online", onOnline);
  } else {
    schedule();
  }
}

function onOnline(): void {
  void settlePendingLogout();
}

function schedule(): void {
  if (timer) clearTimeout(timer);
  const delay = RETRY_DELAYS_MS[Math.min(attempt, RETRY_DELAYS_MS.length - 1)];
  attempt += 1;
  timer = setTimeout(() => void settlePendingLogout(), delay);
  window.addEventListener("online", onOnline);
}

/** `true` once nothing is left to end. */
async function tryOnce(): Promise<boolean> {
  if (held) {
    const status = await endSession(held);
    if (status >= 200 && status < 300) {
      setLogoutPending(false);
      return true;
    }
    if (status !== 401 && status !== 403) return false;
    // The token ran out (or its session is over): ask with the cookie.
    held = null;
  }
  // Signed in again meanwhile: the cookie belongs to the new session.
  if (!isLogoutPending() || browserState.accessToken !== null) return true;

  const base = browserState.serverUrl.replace(/\/+$/, "");
  let over = false;
  await withRefreshLock(async () => {
    const response = await fetch(`${base}/auth/refresh`, {
      method: "POST",
      credentials: "include",
      signal: AbortSignal.timeout(REFRESH_TIMEOUT_MS),
    });
    if (response.status === 401 || response.status === 403) {
      over = true;
      return false;
    }
    if (!response.ok) return false;
    const body = (await response.json()) as { access_token?: string };
    if (body.access_token) held = { base, token: body.access_token };
    return true;
  });
  if (over) {
    setLogoutPending(false);
    return true;
  }
  if (!held) return false;
  const status = await endSession(held);
  if (status < 200 || status >= 300) return false;
  setLogoutPending(false);
  return true;
}

/**
 * End exactly this session: its own bearer and no cookies, so a session
 * started meanwhile is never touched.
 */
async function endSession(session: { base: string; token: string }): Promise<number> {
  const response = await fetch(`${session.base}/auth/logout`, {
    method: "POST",
    headers: { Authorization: `Bearer ${session.token}` },
    credentials: "omit",
    signal: AbortSignal.timeout(REFRESH_TIMEOUT_MS),
  });
  return response.status;
}
