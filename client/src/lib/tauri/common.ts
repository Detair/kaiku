/**
 * Shared helpers for the Tauri command wrapper layer.
 *
 * Contains browser state (server URL, access token), the native session
 * cache (native mode: tokens are owned by Rust, the webview only sees the
 * access token), HTTP request helpers, upload authentication, file-size
 * validation, and the Tauri/browser mode detection flag. Other domain modules in this directory import from
 * here rather than duplicating state.
 */

import { isTauri as coreIsTauri } from "@tauri-apps/api/core";
import { codeIs } from "../errorCode";
import { canonicalServerAddress } from "../serverAddress";
import type { User } from "../types";

// ============================================================================
// Tauri detection
// ============================================================================

/**
 * True when the webview runs inside the Tauri desktop shell (contract C6).
 *
 * Uses the Tauri core's own flag, which is set regardless of
 * `withGlobalTauri`. Always call it — an uncalled function is truthy
 * (`bun run lint:tauri-commands` enforces this).
 */
export function isTauri(): boolean {
  return coreIsTauri();
}

// ============================================================================
// Session types
// ============================================================================

/**
 * Result of a session restore. `error_reason`: `session_expired`,
 * `network_error`, `keyring_unavailable` (desktop: the stored login could not
 * be read) or `logout_pending` (browser: a sign-out has not reached the server).
 */
export interface SessionRestoreResult {
  user: User | null;
  error_reason: string | null;
}

/** Auth response type from server (browser mode). */
export interface AuthResponse {
  access_token: string;
  expires_in: number;
  token_type: string;
  setup_required: boolean;
  /** C27: the new session's id, assurance and absolute cap (absent on older servers). */
  session_id?: string;
  assurance?: "full" | "probation";
  absolute_expires_at?: string;
}

/** Auth result type (returned by login/register). */
export interface AuthResult {
  user: User;
  setup_required: boolean;
  /** Native mode: `false` when the OS keyring could not store the login. */
  persisted?: boolean;
  /** Native mode: the generation the session was installed with (ends exactly it). */
  session_generation?: number;
}

/** Native mode: base URL and access token provided by the Rust session. */
export interface NativeAuthInfo {
  server_url: string;
  access_token: string;
  expires_at_ms: number;
}

/** Base URL and access token for a request, in either mode. */
export interface AuthContext {
  baseUrl: string;
  accessToken: string | null;
}

// ============================================================================
// File upload limits
// ============================================================================

/** Upload limits response from server. */
interface UploadLimitsResponse {
  max_avatar_size: number;
  max_emoji_size: number;
  max_upload_size: number;
}

/**
 * File upload size limits fetched from server.
 * Falls back to defaults if fetch fails.
 */
let uploadLimits: UploadLimitsResponse = {
  max_avatar_size: 5 * 1024 * 1024, // 5MB default
  max_emoji_size: 256 * 1024, // 256KB default
  max_upload_size: 50 * 1024 * 1024, // 50MB default
};

/**
 * Fetch upload size limits from server.
 * Should be called on app startup.
 */
export async function fetchUploadLimits(): Promise<void> {
  try {
    const serverUrl = getServerUrl();
    const response = await fetch(`${serverUrl}/api/config/upload-limits`, { redirect: "error" });

    if (!response.ok) {
      console.error(
        `[Upload Limits] Failed to fetch (HTTP ${response.status}), using defaults`,
      );
      return;
    }

    let data: unknown;
    try {
      data = await response.json();
    } catch (parseError) {
      console.error(
        "[Upload Limits] Failed to parse JSON response:",
        parseError,
      );
      console.error(
        "[Upload Limits] Response was not valid JSON - using defaults",
      );
      return;
    }

    // Validate response structure
    const obj = data as Record<string, unknown>;
    if (
      !data ||
      typeof data !== "object" ||
      typeof obj["max_avatar_size"] !== "number" ||
      typeof obj["max_emoji_size"] !== "number" ||
      typeof obj["max_upload_size"] !== "number"
    ) {
      console.error("[Upload Limits] Invalid response structure:", data);
      console.error(
        "[Upload Limits] Expected {max_avatar_size: number, max_emoji_size: number, max_upload_size: number}",
      );
      return;
    }

    // Validate limits are positive
    const limits = data as UploadLimitsResponse;
    if (
      limits.max_avatar_size <= 0 ||
      limits.max_emoji_size <= 0 ||
      limits.max_upload_size <= 0
    ) {
      console.error(
        "[Upload Limits] Invalid limit values (must be positive):",
        limits,
      );
      return;
    }

    uploadLimits = limits;
    console.log(
      "[Upload Limits] Successfully fetched from server:",
      uploadLimits,
    );
  } catch (error) {
    console.error("[Upload Limits] Unexpected error fetching limits:", error);
    console.error("[Upload Limits] Using defaults as fallback");
  }
}

export type UploadType = "avatar" | "emoji" | "attachment";

/**
 * Format bytes to human-readable size.
 *
 * Matches server implementation in util.rs for consistency.
 */
export function formatFileSize(bytes: number): string {
  if (bytes < 1024) {
    return `${bytes} bytes`;
  } else if (bytes < 1024 * 1024) {
    return `${Math.floor(bytes / 1024)}KB`;
  } else {
    return `${(bytes / (1024 * 1024)).toFixed(1)}MB`;
  }
}

/**
 * Get formatted upload size limit for UI display.
 * @param type - Type of upload (avatar, emoji, or attachment)
 * @returns Human-readable size string (e.g., "5MB", "256KB")
 */
export function getUploadLimitText(type: UploadType): string {
  const maxSize =
    type === "avatar"
      ? uploadLimits.max_avatar_size
      : type === "emoji"
        ? uploadLimits.max_emoji_size
        : uploadLimits.max_upload_size;

  return formatFileSize(maxSize);
}

/**
 * Validate file size on frontend before upload.
 * Uses limits fetched from server, with fallback to hardcoded defaults.
 *
 * @param file - File to validate
 * @param type - Type of upload (avatar, emoji, or attachment)
 * @returns Error message if file is too large, null if valid
 */
export function validateFileSize(
  file: File,
  type: UploadType,
): string | null {
  const maxSize =
    type === "avatar"
      ? uploadLimits.max_avatar_size
      : type === "emoji"
        ? uploadLimits.max_emoji_size
        : uploadLimits.max_upload_size;

  if (file.size > maxSize) {
    return `File too large (${formatFileSize(file.size)}). Maximum size is ${formatFileSize(maxSize)}.`;
  }
  return null;
}

// ============================================================================
// Browser auth state (when not in Tauri)
// ============================================================================

export const browserState = {
  serverUrl: typeof window !== "undefined" ? window.location.origin : "",
  accessToken: null as string | null,
  /**
   * The server that issued `accessToken` (base URL). The bearer goes only
   * there, even if a pre-session page names another server meanwhile
   * (Argon review 5 #1). `null`: not bound (set directly, e.g. by tests).
   */
  tokenServerUrl: null as string | null,
  tokenExpiresAt: null as number | null,
  refreshTimer: null as ReturnType<typeof setTimeout> | null,
};

function trimBase(url: string): string {
  return url.trim().replace(/\/+$/, "");
}

/**
 * Browser: the access token, only for the server that issued it. A token
 * without a bound server is never sent (fail closed, Fable R5): every setter
 * binds it (`setBrowserToken`, the refresh).
 */
export function browserBearer(serverUrl: string = browserState.serverUrl): string | null {
  const token = browserState.accessToken;
  const bound = browserState.tokenServerUrl;
  if (!token || bound === null) return null;
  return bound === trimBase(serverUrl) ? token : null;
}

/** Browser: install a session's access token, bound to its server. */
export function setBrowserToken(serverUrl: string, accessToken: string, expiresIn: number): void {
  const base = trimBase(serverUrl);
  browserState.serverUrl = base;
  browserState.tokenServerUrl = base;
  browserState.accessToken = accessToken;
  browserState.tokenExpiresAt = Date.now() + expiresIn * 1000;
  // A new sign-in: the cookie is this session's, not a signed-out one's.
  storePendingLogouts([]);
  // Only a finished sign-in lifts the sign-out's block, not a started one.
  setSessionRestoreBlocked(false);
  setSessionHint(true);
  sessionRefused = false;
  lastSessionId = sessionIdOf(accessToken);
}

/** Browser: the server told this tab that its session is over. */
let sessionRefused = false;

/**
 * Whether the server ended this tab's session. Without that, a missing access
 * token says nothing about the cookie, whose session may still live.
 */
export function wasSessionRefused(): boolean {
  return sessionRefused;
}

/** The session id (`sid`) an access token belongs to. */
export function sessionIdOf(token: string): string | null {
  try {
    const payload = token.split(".")[1].replace(/-/g, "+").replace(/_/g, "/");
    const claims = JSON.parse(atob(payload)) as { sid?: unknown };
    return typeof claims.sid === "string" ? claims.sid : null;
  } catch {
    return null;
  }
}

/** Browser: the last session this tab had a token of. */
let lastSessionId: string | null = null;

/** Browser: this tab's session, also while its access token is missing. */
export function currentSessionId(): string | null {
  return browserState.accessToken ? sessionIdOf(browserState.accessToken) : lastSessionId;
}

/** localStorage: ids of the sessions signed out here but not yet on the server. */
const LOGOUT_PENDING_KEY = "kaiku:logout-pending";
/** localStorage: this browser had a session when it last heard from the server. */
const SESSION_HINT_KEY = "kaiku:had-session";

function setFlag(key: string, on: boolean): void {
  try {
    if (on) localStorage.setItem(key, "1");
    else localStorage.removeItem(key);
  } catch {
    // Storage blocked: only this page knows.
  }
}

function hasFlag(key: string): boolean {
  try {
    return localStorage.getItem(key) === "1";
  } catch {
    return false;
  }
}

/** Stands for the session id if a signed-out session's token carried none. */
export const UNKNOWN_SESSION = "?";

/** Browser: the sessions the server still has to end (`pendingLogout.ts`). */
export function pendingLogouts(): string[] {
  try {
    return parsePendingLogouts(localStorage.getItem(LOGOUT_PENDING_KEY));
  } catch {
    return [];
  }
}

/** The session ids in a stored value (also the two values of a `storage` event). */
export function parsePendingLogouts(stored: string | null): string[] {
  try {
    const ids: unknown = JSON.parse(stored ?? "[]");
    return Array.isArray(ids) ? ids.filter((id): id is string => typeof id === "string") : [];
  } catch {
    return [];
  }
}

function storePendingLogouts(ids: string[]): void {
  try {
    if (ids.length > 0) localStorage.setItem(LOGOUT_PENDING_KEY, JSON.stringify(ids));
    else localStorage.removeItem(LOGOUT_PENDING_KEY);
  } catch {
    // Storage blocked: only this page knows.
  }
}

export function addPendingLogout(sessionId: string): void {
  storePendingLogouts([...pendingLogouts().filter((id) => id !== sessionId), sessionId]);
}

/** Only this one: another tab may have signed out another session meanwhile. */
export function removePendingLogout(sessionId: string): void {
  storePendingLogouts(pendingLogouts().filter((id) => id !== sessionId));
}

/**
 * Before a request that may answer with a new session's cookie: a sign-out
 * that does not know its session could only find it through the cookie, and
 * would then end the new one. All tabs share the list. The restore block
 * stays, so the signed-out account does not come back.
 */
export function dropUnknownLogout(): void {
  if (isLogoutPending(UNKNOWN_SESSION)) removePendingLogout(UNKNOWN_SESSION);
}

/** Whether any sign-out, or that of `sessionId`, is still to be confirmed. */
export function isLogoutPending(sessionId?: string): boolean {
  const ids = pendingLogouts();
  return sessionId === undefined ? ids.length > 0 : ids.includes(sessionId);
}

/** The localStorage key other tabs watch for sign-outs. */
export function isLogoutPendingKey(key: string | null): boolean {
  return key === LOGOUT_PENDING_KEY;
}

/** Browser: remember whether there is a session to come back to. */
export function setSessionHint(present: boolean): void {
  setFlag(SESSION_HINT_KEY, present);
}

export function hasSessionHint(): boolean {
  return hasFlag(SESSION_HINT_KEY);
}

const SESSION_RESTORE_BLOCK_KEY = "kaiku:skip-session-restore";

/**
 * Browser: after a sign-out the cookie restores no session, until somebody
 * has signed in again (`setBrowserToken`).
 */
export function setSessionRestoreBlocked(blocked: boolean) {
  if (typeof localStorage === "undefined") {
    return;
  }

  setFlag(SESSION_RESTORE_BLOCK_KEY, blocked);
}

export function isSessionRestoreBlocked(): boolean {
  if (typeof localStorage === "undefined") {
    return false;
  }

  return hasFlag(SESSION_RESTORE_BLOCK_KEY);
}

/**
 * Pick the server URL to restore. The browser app is served from the server's
 * own origin, so a stored URL for another origin (an earlier visit on another
 * host) is stale and ignored. `VITE_SERVER_URL` (dev/test) and Tauri keep
 * using the stored value. The web image builds with `VITE_SERVER_URL` empty,
 * so the guard is active there. The desktop app only takes an address its
 * server rule allows.
 */
export function resolveStoredServerUrl(stored: string | null, fallback: string): string {
  if (!stored) return fallback;
  if (isTauri()) return canonicalServerAddress(stored) ?? fallback;
  if (import.meta.env.VITE_SERVER_URL) return stored;
  try {
    if (new URL(stored).origin !== window.location.origin) return fallback;
  } catch {
    return fallback;
  }
  return stored;
}

// Initialize server URL from localStorage (tokens are in-memory only)
if (typeof localStorage !== "undefined") {
  browserState.serverUrl = resolveStoredServerUrl(
    localStorage.getItem("serverUrl"),
    browserState.serverUrl,
  );
}

/** Window event: the session ended for good (no silent refresh retry). */
export const SESSION_ENDED_EVENT = "kaiku:session-ended";

/** Why the session ended; selects the message shown on the sign-in prompt. */
export type SessionEndReason = "expired" | "revoked" | "banned" | "reused";

/** Window event: a request needs a full session (403 `FULL_SESSION_REQUIRED`, C27). */
export const FULL_SESSION_REQUIRED_EVENT = "kaiku:full-session-required";

/** The full-session event is dispatched at most once per this interval. */
const FULL_SESSION_EVENT_GAP_MS = 2_000;
let lastFullSessionEventAt = -Infinity;

/** Browser: drop the local session and tell the app to show the sign-in prompt. */
export function endBrowserSession(reason: SessionEndReason): void {
  clearBrowserTokens();
  sessionRefused = true;
  window.dispatchEvent(
    new CustomEvent(SESSION_ENDED_EVENT, { detail: { reason } }),
  );
}

/** Clear in-memory browser auth state. */
export function clearBrowserTokens() {
  if (browserState.refreshTimer) {
    clearTimeout(browserState.refreshTimer);
    browserState.refreshTimer = null;
  }
  browserState.accessToken = null;
  browserState.tokenServerUrl = null;
  browserState.tokenExpiresAt = null;
  refreshFailures = 0;
}

// ============================================================================
// Native session cache (Tauri)
// ============================================================================

let nativeAuthInfo: NativeAuthInfo | null = null;

/**
 * Whether `kaiku:session-expired` was already dispatched for the current
 * native session. Kept apart from the cache: the cache can be empty while a
 * session is live (startup before the first `get_auth_info`, a failed
 * `loadNativeAuthInfo`), and an expiry reported then must still be shown.
 * Reset when a session hands out a token again.
 */
let nativeSessionExpiryReported = false;
let nativeExpiryReason: "expired" | "reused" | null = null;

/** localStorage: the server the desktop app used last (it survives a sign-out). */
export const LAST_SERVER_KEY = "kaiku:last-server";

/**
 * The restore was given up for a sign-in: what Rust still says about its
 * session is not taken, until a later `get_auth_info` names another one.
 */
let restoreGivenUp = false;
/** Settles once Rust has dropped the session of the given-up restore. */
let givingUpRestore: Promise<void> = Promise.resolve();

/** Native mode: forget the session of a restore the person gave up, here and in Rust. */
export function abandonNativeRestore(): Promise<void> {
  setNativeAuthInfo(null);
  restoreGivenUp = true;
  const told = import("@tauri-apps/api/core").then(({ invoke }) => invoke<void>("abandon_restore"));
  givingUpRestore = told.catch(() => undefined);
  return told;
}

/** Cache (or clear) the auth info handed out by the Rust session. */
export function setNativeAuthInfo(info: NativeAuthInfo | null): void {
  if (info && restoreGivenUp) return;
  nativeAuthInfo = info;
  if (info) {
    browserState.serverUrl = info.server_url;
    try {
      localStorage.setItem(LAST_SERVER_KEY, info.server_url);
    } catch {
      // Storage blocked: the sign-in page asks for the address next time.
    }
    nativeSessionExpiryReported = false;
    nativeExpiryReason = null;
  }
}

/** Fetch the current auth info from Rust and cache it. */
export async function loadNativeAuthInfo(): Promise<NativeAuthInfo | null> {
  const { invoke } = await import("@tauri-apps/api/core");
  const asked = givingUpRestore;
  await asked;
  const info = await invoke<NativeAuthInfo | null>("get_auth_info");
  // The restore was given up while Rust answered: that was its session.
  if (asked !== givingUpRestore) return nativeAuthInfo;
  if (info) restoreGivenUp = false;
  setNativeAuthInfo(info);
  return info;
}

/** Base URL and access token for the next request. */
export async function getAuthContext(): Promise<AuthContext> {
  if (!isTauri()) {
    const baseUrl = getServerUrl().replace(/\/+$/, "");
    return { baseUrl, accessToken: browserBearer(baseUrl) };
  }
  const info = nativeAuthInfo ?? (await loadNativeAuthInfo());
  return {
    baseUrl: (info?.server_url ?? getServerUrl()).replace(/\/+$/, ""),
    accessToken: info?.access_token ?? null,
  };
}

/**
 * Native mode: the Rust session has ended (refresh token rejected). Clears
 * the cache and dispatches `kaiku:session-expired` once, however many paths
 * report it (the `auth:session_expired` event, `refresh_session` returning
 * `null`, a `session_request` failing with "Session expired"). A refresh
 * token used twice (`reused`, C27) ends the session for good instead.
 */
export function expireNativeSession(reason: "expired" | "reused" = "expired"): void {
  // A "reused" report after a plain expiry still ends the session for good
  // with its own reason (Argon review 5 #7); anything else is reported once.
  if (nativeSessionExpiryReported && !(reason === "reused" && nativeExpiryReason === "expired")) return;
  nativeSessionExpiryReported = true;
  nativeExpiryReason = reason;
  setNativeAuthInfo(null);
  if (reason === "reused") {
    window.dispatchEvent(new CustomEvent(SESSION_ENDED_EVENT, { detail: { reason } }));
    return;
  }
  window.dispatchEvent(new CustomEvent("kaiku:session-expired"));
}

/**
 * A request needs a full session (403 `FULL_SESSION_REQUIRED`): the app
 * shows one dialog; repeats within 2 s do not stack it. Used by the browser
 * path below and by the desktop's native requests (Argon review 5 #2).
 */
export function reportFullSessionRequired(): void {
  const now = Date.now();
  if (typeof window !== "undefined" && now - lastFullSessionEventAt >= FULL_SESSION_EVENT_GAP_MS) {
    lastFullSessionEventAt = now;
    window.dispatchEvent(new CustomEvent(FULL_SESSION_REQUIRED_EVENT));
  }
}

/** Window event (desktop): the renewed login could not be stored on this computer. */
export const LOGIN_NOT_REMEMBERED_EVENT = "kaiku:login-not-remembered";

/** `Display` of the Rust `SessionError::Expired`. */
export const NATIVE_SESSION_EXPIRED = "Session expired";

/** Set once the native auth listeners are registered. */
let nativeAuthEventsInitialized = false;
let nativeAuthEventsInit: Promise<void> | null = null;

/**
 * Follow the Rust refresh scheduler: new access tokens update the cache, an
 * ended session becomes `kaiku:session-expired`, a login that could not be
 * stored `kaiku:login-not-remembered`. Idempotent; concurrent
 * callers share one setup, and a failed setup is retried by the next call
 * instead of leaving the events unwired.
 */
export function initNativeAuthEvents(): Promise<void> {
  if (!isTauri() || nativeAuthEventsInitialized) return Promise.resolve();
  nativeAuthEventsInit ??= registerNativeAuthEvents().finally(() => {
    nativeAuthEventsInit = null;
  });
  return nativeAuthEventsInit;
}

async function registerNativeAuthEvents(): Promise<void> {
  const { listen } = await import("@tauri-apps/api/event");
  const registered: (() => void)[] = [];
  try {
    registered.push(
      await listen<NativeAuthInfo>("auth:token_refreshed", (event) => {
        setNativeAuthInfo(event.payload);
      }),
    );
    registered.push(
      await listen<{ reason?: string } | null>("auth:session_expired", (event) => {
        expireNativeSession(event.payload?.reason === "reused" ? "reused" : "expired");
      }),
    );
    registered.push(
      await listen("auth:not_remembered", () => {
        window.dispatchEvent(new CustomEvent(LOGIN_NOT_REMEMBERED_EVENT));
      }),
    );
  } catch (err) {
    for (const unlisten of registered) unlisten();
    throw err;
  }
  nativeAuthEventsInitialized = true;
}

/**
 * Wait after a transient refresh failure (offline, 5xx, no answer) before
 * retrying. Short: if only the answer was lost, the server repeats it for two
 * minutes and then takes the old token for a stolen one.
 */
const REFRESH_RETRY_MS = 5_000;
/** After this many failures in a row the retries slow down. */
const REFRESH_QUICK_RETRIES = 20;
const REFRESH_SLOW_RETRY_MS = 30_000;
/** How long one refresh waits for its answer. */
export const REFRESH_TIMEOUT_MS = 10_000;

/**
 * Schedule automatic token refresh before expiration (browser mode).
 * Refreshes 1 minute before the token expires. Only a rejected refresh
 * (401/403, tokens cleared) ends the session; transient failures keep the
 * tokens and retry after a few seconds.
 */
export function scheduleTokenRefresh() {
  // Clear any existing timer
  if (browserState.refreshTimer) {
    clearTimeout(browserState.refreshTimer);
    browserState.refreshTimer = null;
  }

  if (!browserState.tokenExpiresAt) {
    return;
  }

  const now = Date.now();
  const expiresAt = browserState.tokenExpiresAt;
  // Refresh 60 seconds before expiration, but at least 10 seconds from now
  const refreshIn = Math.max(expiresAt - now - 60000, 10000);

  console.log(
    `[Auth] Scheduling token refresh in ${Math.round(refreshIn / 1000)}s`,
  );

  browserState.refreshTimer = setTimeout(() => {
    void runScheduledRefresh();
  }, refreshIn);
}

async function runScheduledRefresh(): Promise<void> {
  browserState.refreshTimer = null;
  if (await refreshAccessToken()) return;
  if (browserState.accessToken === null) {
    console.warn("[Auth] Scheduled token refresh rejected — session ended");
    window.dispatchEvent(new CustomEvent("kaiku:session-expired"));
    return;
  }
  if (browserState.refreshTimer === null) scheduleRefreshRetry();
}

let refreshFailures = 0;

/**
 * Ask again soon after a refresh without a usable answer, whoever asked: the
 * server may have rotated the token already.
 */
function scheduleRefreshRetry(): void {
  refreshFailures += 1;
  const delay = refreshFailures <= REFRESH_QUICK_RETRIES ? REFRESH_RETRY_MS : REFRESH_SLOW_RETRY_MS;
  console.warn(`[Auth] Token refresh failed — retrying in ${delay / 1000}s`);
  if (browserState.refreshTimer) clearTimeout(browserState.refreshTimer);
  browserState.refreshTimer = setTimeout(() => {
    void runScheduledRefresh();
  }, delay);
}

/**
 * Refresh the access token. Browser mode sends a credentialed request so the
 * server reads the HttpOnly cookie; native mode asks the Rust session
 * (`refresh_session`), which owns the refresh token.
 *
 * Single-flight: concurrent callers share one in-flight request. The server
 * rotates the refresh token on every use, so two parallel refreshes race —
 * the winner rotates the cookie and the loser's 401 used to clear the very
 * session the winner just established (observed as pairs of
 * "Token refresh failed: 401" and a bounce to /login on reload).
 */
let refreshInFlight: Promise<boolean> | null = null;

/** Browser: the last refresh got no usable answer (as opposed to a refusal). */
let refreshUnanswered = false;

/** Whether the last browser refresh failed without the server refusing it. */
export function wasRefreshUnanswered(): boolean {
  return refreshUnanswered;
}

function refreshWithoutAnswer(): false {
  refreshUnanswered = true;
  if (browserState.accessToken !== null) scheduleRefreshRetry();
  return false;
}

export function refreshAccessToken(): Promise<boolean> {
  if (refreshInFlight) {
    return refreshInFlight;
  }
  refreshInFlight = withRefreshLock(doRefreshAccessToken).finally(() => {
    refreshInFlight = null;
  });
  return refreshInFlight;
}

/** Held by whatever may replace the session cookie; shared by all tabs. */
const REFRESH_LOCK = "kaiku-refresh";

/** The browser's Web Locks, if it has them. */
function webLocks(): LockManager | undefined {
  return typeof navigator !== "undefined" ? (navigator as Navigator & { locks?: LockManager }).locks : undefined;
}

/**
 * Browser: serialise refreshes across tabs with a Web Lock (B.4): two tabs
 * rotating the shared refresh cookie at once would look like a reused token.
 * Without `navigator.locks` (old browsers, the desktop app) the in-tab single
 * flight is all there is.
 */
export function withRefreshLock(run: () => Promise<boolean>): Promise<boolean> {
  const locks = webLocks();
  if (isTauri() || !locks?.request) return run();
  // A refused lock request (no permission, aborted) must not reject: callers
  // treat a refresh as never throwing (Fable m7).
  return (locks.request(REFRESH_LOCK, run) as Promise<boolean>).catch((err: unknown) => {
    console.warn("[Auth] Refresh lock failed:", err instanceof Error ? err.message : err);
    return false;
  });
}

/** How long each request that finishes a sign-in may take: it holds the lock. */
export const SIGN_IN_TIMEOUT_MS = 30_000;

/**
 * Browser: everything from the request that answers with a new session's
 * cookie until its token is installed runs in `finish`, under the lock of the
 * refresh. No tab then renews, or catches up on a sign-out, with a cookie that
 * is just being replaced. A sign-out that does not know its session is dropped
 * first; one that another tab adds meanwhile waits for the lock, and
 * `setBrowserToken` has emptied the list by then. Rejects like `finish`.
 */
export async function finishBrowserSignIn<T>(finish: () => Promise<T>): Promise<T> {
  const run = () => {
    dropUnknownLogout();
    return finish();
  };
  const locks = webLocks();
  if (!locks?.request) return run();
  let started = false;
  try {
    return (await locks.request(REFRESH_LOCK, () => {
      started = true;
      return run();
    })) as T;
  } catch (err) {
    // The sign-in's own failure, or a refused lock: that one keeps nobody out.
    if (started) throw err;
    console.warn("[Auth] Refresh lock failed:", err instanceof Error ? err.message : err);
    return run();
  }
}

/** The `error` code of a refused refresh, if the body names one. */
async function refreshErrorCode(response: Response): Promise<unknown> {
  try {
    const body = (await response.json()) as { error?: unknown };
    return body?.error;
  } catch {
    return undefined;
  }
}

/**
 * Native refresh. `null` from Rust means the session has ended; a rejected
 * invoke (offline, 5xx) is transient and keeps the cached token.
 */
async function doRefreshNative(): Promise<boolean> {
  try {
    const { invoke } = await import("@tauri-apps/api/core");
    const info = await invoke<NativeAuthInfo | null>("refresh_session");
    if (!info) {
      console.warn("[Auth] Session ended (refresh rejected)");
      expireNativeSession();
      return false;
    }
    setNativeAuthInfo(info);
    return true;
  } catch (error) {
    console.error("[Auth] Token refresh error:", error);
    return false;
  }
}

async function doRefreshAccessToken(): Promise<boolean> {
  if (isTauri()) return doRefreshNative();
  refreshUnanswered = false;
  // Without a token there is only the cookie, and after a sign-out (here or in
  // another tab) it restores nothing.
  const before = browserState.accessToken;
  const signedOut = () => before === null && (isLogoutPending() || isSessionRestoreBlocked());
  if (signedOut()) return false;
  // Signed out in another tab, which could not reach the server.
  if (before !== null && isLogoutPending(sessionIdOf(before) ?? UNKNOWN_SESSION)) {
    endBrowserSession("revoked");
    return false;
  }
  // Signed out or in while the request ran: neither its answer nor its error
  // is this tab's any more. Asked again after every wait.
  const overtaken = () => browserState.accessToken !== before;
  try {
    console.log("[Auth] Refreshing access token...");

    // The session's own server, even if a pre-session page named another.
    const baseUrl = (browserState.tokenServerUrl ?? browserState.serverUrl).replace(/\/+$/, "");

    // The server reads the HttpOnly refresh cookie.
    const response = await fetch(`${baseUrl}/auth/refresh`, {
      method: "POST",
      credentials: "include",
      redirect: "error",
      signal: AbortSignal.timeout(REFRESH_TIMEOUT_MS),
    });

    if (overtaken()) return browserState.accessToken !== null;
    if (signedOut()) return false;
    if (!response.ok) {
      console.error("[Auth] Token refresh failed:", response.status);
      // Only an explicit rejection ends the session. Other statuses (e.g. a
      // 502/503 from a proxy while the server restarts) are transient, like a
      // network error: keep the tokens so the caller can retry later.
      const code =
        response.status === 401 || response.status === 403 ? await refreshErrorCode(response) : undefined;
      if (overtaken()) return browserState.accessToken !== null;
      if (response.status === 403 && codeIs(code, "ACCOUNT_BANNED")) {
        endBrowserSession("banned");
        return false;
      }
      // C27: the refresh token was used twice; the server ended the session.
      if (response.status === 401 && codeIs(code, "SESSION_REUSED")) {
        endBrowserSession("reused");
        return false;
      }
      if (response.status === 401 || response.status === 403) {
        clearBrowserTokens();
        sessionRefused = true;
        setSessionHint(false);
        return false;
      }
      return refreshWithoutAnswer();
    }

    let data: AuthResponse;
    try {
      data = await response.json();
    } catch (parseError) {
      if (overtaken()) return browserState.accessToken !== null;
      // Broken off, or not from the server (a captive portal): no answer.
      console.error("[Auth] Token refresh returned no usable body:", parseError);
      return refreshWithoutAnswer();
    }

    if (overtaken()) return browserState.accessToken !== null;
    if (!data.access_token) {
      console.error("[Auth] Token refresh returned empty access token");
      return refreshWithoutAnswer();
    }
    if (signedOut()) return false;
    if (isLogoutPending(sessionIdOf(data.access_token) ?? UNKNOWN_SESSION)) return false;

    // Store access token in memory; browser mode relies on HttpOnly cookie
    // for the refresh token so we don't keep it in JS-accessible memory.
    browserState.accessToken = data.access_token;
    browserState.tokenServerUrl = baseUrl;
    browserState.tokenExpiresAt = Date.now() + data.expires_in * 1000;
    refreshFailures = 0;
    sessionRefused = false;
    lastSessionId = sessionIdOf(data.access_token);
    setSessionHint(true);

    console.log("[Auth] Token refreshed successfully");

    // Schedule the next refresh
    scheduleTokenRefresh();

    return true;
  } catch (error) {
    if (overtaken()) return browserState.accessToken !== null;
    console.error("[Auth] Token refresh error:", error);
    return refreshWithoutAnswer();
  }
}

/**
 * Refresh now, whatever the token's remaining lifetime. Resolves `false` only
 * when the session is definitively over; throws on a transient failure
 * (offline, 5xx) so the caller backs off instead of treating the stale token
 * as renewed.
 */
export async function forceRefreshAccessToken(): Promise<boolean> {
  if (await refreshAccessToken()) return true;
  const kept = isTauri() ? nativeAuthInfo !== null : browserState.accessToken !== null;
  if (!kept) return false;
  throw new Error("Token refresh failed; will retry");
}

/**
 * Make sure the access token is valid for at least `minValidityMs` more,
 * refreshing it if not. Used before a WebSocket reconnect (the socket
 * authenticates with the access token, which may have expired during sleep).
 *
 * Returns `false` only when the session is gone (the refresh was rejected
 * with 401/403 and the tokens were cleared). A refresh that failed for
 * transient reasons (offline, 5xx while the server restarts) returns `true`:
 * the reconnect attempt then fails and backs off, and the next attempt
 * refreshes again.
 */
export async function ensureFreshAccessToken(
  minValidityMs = 60_000,
): Promise<boolean> {
  if (isTauri()) {
    if (
      nativeAuthInfo &&
      nativeAuthInfo.expires_at_ms - Date.now() >= minValidityMs
    ) {
      return true;
    }
    if (await refreshAccessToken()) return true;
    return nativeAuthInfo !== null;
  }
  const expiresAt = browserState.tokenExpiresAt;
  if (
    browserState.accessToken &&
    expiresAt !== null &&
    expiresAt - Date.now() >= minValidityMs
  ) {
    return true;
  }
  if (await refreshAccessToken()) return true;
  return browserState.accessToken !== null;
}

// On browser load, attempt to restore session from HttpOnly cookie.
// The cookie is sent automatically; the server returns a fresh access token.
if (!isTauri() && !browserState.accessToken) {
  if (!isSessionRestoreBlocked()) {
    // refreshAccessToken never throws (returns false on failure), so no .catch() needed.
    void refreshAccessToken();
  }
}

// When the tab becomes visible again, check if the token needs refreshing.
// Browsers throttle/pause setTimeout in background tabs, so the scheduled
// refresh may not fire before the access token expires.
if (!isTauri() && typeof document !== "undefined") {
  document.addEventListener("visibilitychange", async () => {
    if (document.hidden) return;
    if (!browserState.accessToken) return;

    const now = Date.now();
    const expiresAt = browserState.tokenExpiresAt;

    // Refresh if expired or within 60s of expiry
    if (expiresAt && expiresAt - now < 60000) {
      console.warn(
        "[Kaiku:Auth] Visibility refresh: token expired/near-expiry, refreshing...",
      );
      const success = await refreshAccessToken();
      if (success) {
        console.log("[Kaiku:Auth] Visibility refresh: success");
      }
      // If refresh fails, refreshAccessToken clears in-memory tokens.
      // The scheduled refresh timer (if it fires late after being throttled)
      // will dispatch kaiku:session-expired, which the auth store handles.
      // This visibility handler is a fallback for when the timer was
      // throttled in a background tab and hasn't fired yet.
    }
  });
}

// ============================================================================
// HTTP helpers
// ============================================================================

/** Error with HTTP status code for structured error detection. */
export class HttpError extends Error {
  constructor(
    public readonly status: number,
    message: string,
    /** Server error code from the body's `error` field (contract C16). */
    public readonly code?: string,
    /**
     * Extra fields the error body carries next to `error` (C26–C29 common
     * rules: `tries_left`, `recovery_codes_left`, `ready_at`, `state`, `reason`).
     */
    public readonly details: Record<string, unknown> = {},
    /** Seconds from a `Retry-After` header (429 `TOO_MANY_ATTEMPTS`). */
    public readonly retryAfter?: number,
  ) {
    super(message);
    this.name = "HttpError";
  }
}

/** Seconds of a `Retry-After` header (delta-seconds or an HTTP date). */
export function parseRetryAfter(value: string | null, now = Date.now()): number | undefined {
  if (!value) return undefined;
  const trimmed = value.trim();
  if (/^\d+$/.test(trimmed)) return Number(trimmed);
  const at = Date.parse(trimmed);
  return Number.isNaN(at) ? undefined : Math.max(0, Math.ceil((at - now) / 1000));
}

const PRE_SESSION_EXACT = new Set(["/auth/login", "/auth/register", "/auth/refresh"]);

/** Prefixes matched as the path itself or the path followed by `/`. */
const PRE_SESSION_PREFIXES = [
  "/auth/login-attempts",
  "/auth/account-requests/current",
  "/auth/account-requests/oidc",
  "/auth/registration",
  "/auth/enrollments/open",
  "/auth/enrollments/pop-challenge",
  "/auth/enrollments/claim",
  "/auth/enrollments/status",
  "/auth/enrollments/passkey",
  "/auth/device-login",
  "/auth/passkeys/login",
];

/**
 * Calls made before (or outside) a session: sign-in steps, account requests,
 * registration tickets, new-device enrolment routes (C26, C27, C29). They get
 * no bearer and no refresh-and-retry on 401 (a 401 there is an answer, not an
 * expired token). Compared on the path without a query.
 */
export function isPreSessionPath(path: string): boolean {
  const clean = (path.startsWith("/") ? path : `/${path}`).split(/[?#]/)[0];
  if (PRE_SESSION_EXACT.has(clean) || clean === "/auth/account-requests") return true;
  return PRE_SESSION_PREFIXES.some((p) => clean === p || clean.startsWith(`${p}/`));
}

/**
 * HTTP helper for both modes. Base URL and bearer come from
 * `getAuthContext()`. A 401 from a non-auth endpoint triggers one refresh and
 * one retry.
 */
export async function httpRequest<T>(
  method: string,
  path: string,
  body?: unknown,
  signal?: AbortSignal,
): Promise<T> {
  return (await sendHttpRequest<T>(method, path, body, false, signal)).data;
}

/** Like `httpRequest`, but also returns the HTTP status of the success response. */
export async function httpRequestWithStatus<T>(
  method: string,
  path: string,
  body?: unknown,
): Promise<{ data: T; status: number }> {
  return sendHttpRequest<T>(method, path, body, false);
}

async function sendHttpRequest<T>(
  method: string,
  path: string,
  body: unknown,
  isRetry: boolean,
  signal?: AbortSignal,
): Promise<{ data: T; status: number }> {
  const { baseUrl, accessToken: token } = await getAuthContext();

  const headers: Record<string, string> = {};
  if (body !== undefined) {
    headers["Content-Type"] = "application/json";
  }

  const cleanPath = path.startsWith("/") ? path : `/${path}`;
  const isAuthEndpoint = isPreSessionPath(cleanPath);

  if (token && !isAuthEndpoint) {
    headers["Authorization"] = `Bearer ${token}`;
  }

  console.log(`[httpRequest] ${method} ${path}`, {
    hasToken: !!token,
    hasAuthHeader: !!headers["Authorization"],
  });

  const init: RequestInit = {
    method,
    headers,
    body: body ? JSON.stringify(body) : undefined,
    signal,
  };
  // Cookies (refresh cookie, CSRF) only exist in browser mode.
  if (!isTauri()) {
    init.credentials = "include";
  }

  // The body is for this server only.
  const response = await fetch(`${baseUrl}${cleanPath}`, { ...init, redirect: "error" });

  if (response.status === 401 && !isAuthEndpoint && !isRetry) {
    if (await refreshAccessToken()) {
      return sendHttpRequest<T>(method, path, body, true, signal);
    }
  }

  if (!response.ok) {
    let errorMessage = `HTTP ${response.status}: ${response.statusText}`;

    // Read the body once as text: a failed json() would consume it.
    let rawBody = "";
    try {
      rawBody = await response.text();
    } catch (textError) {
      console.error(
        `[httpRequest] Failed to read error response body for ${path}:`,
        textError,
      );
    }

    let errorBody: ({ error?: string; message?: string } & Record<string, unknown>) | null = null;
    try {
      errorBody = rawBody ? JSON.parse(rawBody) : null;
    } catch {
      if (rawBody.length > 0 && rawBody.length < 500) {
        errorMessage = rawBody;
      }
    }

    if (errorBody && typeof errorBody === "object") {
      // Detect MFA_REQUIRED from server
      if (response.status === 403 && codeIs(errorBody.error, "MFA_REQUIRED")) {
        throw new HttpError(403, "MFA_REQUIRED", "MFA_REQUIRED");
      }
      // C27: this needs a full session (passkey or phone sign-in). The app
      // shows one dialog; repeats within 2 s do not stack it.
      if (response.status === 403 && codeIs(errorBody.error, "FULL_SESSION_REQUIRED")) {
        reportFullSessionRequired();
      }
      errorMessage = errorBody.message || errorBody.error || errorMessage;
    }

    const code =
      errorBody && typeof errorBody === "object" && typeof errorBody.error === "string"
        ? errorBody.error
        : undefined;
    const details: Record<string, unknown> = {};
    if (errorBody && typeof errorBody === "object") {
      for (const [key, value] of Object.entries(errorBody)) {
        if (key !== "error" && key !== "message") details[key] = value;
      }
    }
    throw new HttpError(
      response.status,
      errorMessage,
      code,
      details,
      parseRetryAfter(response.headers?.get?.("Retry-After") ?? null),
    );
  }

  // Handle empty responses
  const text = await response.text();
  if (!text) return { data: null as T, status: response.status };

  try {
    return { data: JSON.parse(text) as T, status: response.status };
  } catch (parseError) {
    console.error(
      `[httpRequest] Failed to parse success response as JSON for ${cleanPath}:`,
      text.slice(0, 200),
    );
    throw new HttpError(
      response.status,
      `Invalid JSON response from ${cleanPath}`,
    );
  }
}

/**
 * Generic fetch helper for API calls.
 * Handles authentication and error handling.
 */
export async function fetchApi<T>(
  path: string,
  options?: {
    method?: string;
    body?: unknown;
  },
): Promise<T> {
  return httpRequest<T>(options?.method ?? "GET", path, options?.body);
}

/**
 * Get auth credentials for fetch-based uploads (both modes).
 */
export async function getUploadAuth(): Promise<{
  token: string | null;
  baseUrl: string;
}> {
  const { baseUrl, accessToken } = await getAuthContext();
  if (isTauri() && !accessToken) {
    throw new Error("Not authenticated");
  }
  return { token: accessToken, baseUrl };
}

// ============================================================================
// Server URL / token accessors
// ============================================================================

/**
 * Server base URL. In browser mode this falls back to the page origin; in
 * native mode `window.location.origin` is `tauri://…` and must never be used,
 * nor any other address the server rule refuses. Never with a trailing slash.
 */
export function getServerUrl(): string {
  const stored = browserState.serverUrl;
  if (isTauri()) return canonicalServerAddress(stored) ?? "";
  return trimBase(stored || (typeof window !== "undefined" ? window.location.origin : ""));
}

/**
 * Get the current access token (for use in URLs that can't use headers).
 */
export function getAccessToken(): string | null {
  if (isTauri()) return nativeAuthInfo?.access_token ?? null;
  return browserBearer();
}
