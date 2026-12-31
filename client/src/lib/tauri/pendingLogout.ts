/**
 * Browser: sign-outs the server has not confirmed yet.
 *
 * The page cannot delete the HttpOnly refresh cookie, so while the server is
 * unreachable the session lives on. Its id is kept in `localStorage`: that
 * keeps this browser from restoring it (`isLogoutPending`, checked by the
 * refresh), and the sign-out is repeated here until the server has ended the
 * session, also after a reload.
 *
 * Only the session signed out is ever ended: requests carry its own bearer and
 * no cookies. A bearer obtained through the cookie is used only if it belongs
 * to that session, not to a newer sign-in that replaced the cookie.
 */

import {
  addPendingLogout,
  browserState,
  endBrowserSession,
  isLogoutPending,
  isLogoutPendingKey,
  isSessionRestoreBlocked,
  isTauri,
  parsePendingLogouts,
  pendingLogouts,
  REFRESH_TIMEOUT_MS,
  removePendingLogout,
  sessionIdOf,
  UNKNOWN_SESSION,
  withRefreshLock,
} from "./common";

/** Waits between attempts; the last one repeats. */
const RETRY_DELAYS_MS = [2_000, 5_000, 10_000, 30_000];

/** How long a sign-out waits for the server before it goes on by itself. */
export const LOGOUT_WAIT_MS = 3_000;

/** Tokens of signed-out sessions, by session id, while this page knows them. */
const held = new Map<string, { base: string; token: string }>();
let timer: ReturnType<typeof setTimeout> | null = null;
let attempt = 0;
let running: Promise<void> = Promise.resolve();

/** The server could not be told about the sign-out; it is being repeated. */
export class LogoutPendingError extends Error {
  constructor() {
    super("Server logout pending");
    this.name = "LogoutPendingError";
  }
}

/** Remember the token of a signed-out session, to end exactly that one. */
export function holdLogout(sessionId: string, base: string, token: string): void {
  held.set(sessionId, { base, token });
  attempt = 0;
}

export function isLogoutUnconfirmed(sessionId: string): boolean {
  return held.has(sessionId) || isLogoutPending(sessionId);
}

/** Repeat the pending sign-outs now (sign-out, page load, back online). Never rejects. */
export function settlePendingLogout(): Promise<void> {
  if (isTauri() || (held.size === 0 && !isLogoutPending())) return Promise.resolve();
  running = running.then(settle);
  return running;
}

async function settle(): Promise<void> {
  if (timer) clearTimeout(timer);
  timer = null;
  let open = false;
  for (const sessionId of new Set([...held.keys(), ...pendingLogouts()])) {
    let done = false;
    try {
      done = await tryOnce(sessionId);
    } catch (err) {
      console.warn("[Auth] Pending sign-out not delivered:", err instanceof Error ? err.message : err);
    }
    if (done) {
      held.delete(sessionId);
      removePendingLogout(sessionId);
    } else {
      open = true;
    }
  }
  if (open) {
    schedule();
  } else {
    attempt = 0;
    window.removeEventListener("online", onOnline);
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
async function tryOnce(sessionId: string): Promise<boolean> {
  let session = held.get(sessionId);
  if (session) {
    const status = await endSession(session);
    if (status >= 200 && status < 300) return true;
    if (status !== 401 && status !== 403) return false;
    // The token ran out (or its session is over): ask with the cookie.
    held.delete(sessionId);
  }

  const answer = await tokenFromCookie(sessionId);
  if (answer === "over") return true;
  if (answer === "unanswered") return false;
  session = answer;
  held.set(sessionId, session);
  const status = await endSession(session);
  return status >= 200 && status < 300;
}

/** A fresh token of `sessionId`, if the cookie still belongs to it. */
async function tokenFromCookie(
  sessionId: string,
): Promise<{ base: string; token: string } | "over" | "unanswered"> {
  const base = browserState.serverUrl.replace(/\/+$/, "");
  let answer: { base: string; token: string } | "over" | "unanswered" = "unanswered";
  await withRefreshLock(async () => {
    // Signed in again meanwhile: the cookie belongs to the new session.
    if (!isLogoutPending(sessionId) || browserState.accessToken !== null) {
      answer = "over";
      return false;
    }
    const response = await fetch(`${base}/auth/refresh`, {
      method: "POST",
      credentials: "include",
      redirect: "error",
      signal: AbortSignal.timeout(REFRESH_TIMEOUT_MS),
    });
    if (response.status === 401 || response.status === 403) {
      answer = "over";
      return false;
    }
    if (!response.ok) return false;
    const token = ((await response.json()) as { access_token?: string }).access_token;
    if (!token) return false;
    const owner = sessionIdOf(token);
    // Exactly the session signed out: it is ended, whatever became of the list.
    if (owner !== null && owner === sessionId) {
      answer = { base, token };
      return true;
    }
    // Dropped while the server answered: somebody signs in again, and the
    // token may already be theirs.
    if (!isLogoutPending(sessionId)) {
      answer = "over";
      return false;
    }
    const other = sessionId !== UNKNOWN_SESSION && owner !== null;
    answer = other ? "over" : { base, token };
    return !other;
  });
  return answer;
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
    redirect: "error",
    signal: AbortSignal.timeout(REFRESH_TIMEOUT_MS),
  });
  return response.status;
}

// Another tab signed this tab's session out: stop using it here too, and help
// to end it, since the other tab may be closed before the server answers. The
// event carries the list as it was then: by now the sign-out may be confirmed.
if (typeof window !== "undefined" && !isTauri()) {
  window.addEventListener("storage", (event) => {
    if (!isLogoutPendingKey(event.key)) return;
    const token = browserState.accessToken;
    if (token === null) return;
    const sessionId = sessionIdOf(token) ?? UNKNOWN_SESSION;
    const before = parsePendingLogouts(event.oldValue);
    const after = parsePendingLogouts(event.newValue);
    const signedOut = new Set([...after, ...pendingLogouts()]);
    // An unknown one also leaves the list because somebody signs in.
    if (sessionId !== UNKNOWN_SESSION) {
      for (const id of before) signedOut.add(id);
    }
    // Signed out in a tab that does not know its session: this browser's, so
    // this tab's too. Not if somebody has signed in since: a finished sign-in
    // empties the list and lifts the block.
    const unknown =
      after.includes(UNKNOWN_SESSION) &&
      !before.includes(UNKNOWN_SESSION) &&
      (isLogoutPending(UNKNOWN_SESSION) || isSessionRestoreBlocked());
    if (!signedOut.has(sessionId)) {
      if (!unknown) return;
      addPendingLogout(sessionId);
    }
    holdLogout(sessionId, (browserState.tokenServerUrl ?? browserState.serverUrl).replace(/\/+$/, ""), token);
    endBrowserSession("revoked");
    schedule();
  });
}
