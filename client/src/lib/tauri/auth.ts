/**
 * Authentication commands: login, register, logout, session restore,
 * password updates, session management, MFA, and QR login.
 */

import type {
  IdentityListResponse,
  RevokeAllResponse,
  ServerSettings,
  SessionListResponse,
  User,
  UserStatus,
} from "../types";
import { codeIs, messageHasCode } from "@/lib/errorCode";
import { decodeLoginStep, type LoginStep, type RegistrationStarted } from "../types/login";
import {
  browserState,
  clearBrowserTokens,
  expireNativeSession,
  reportFullSessionRequired,
  fetchApi,
  getUploadAuth,
  HttpError,
  httpRequest,
  isTauri,
  loadNativeAuthInfo,
  NATIVE_SESSION_EXPIRED,
  refreshAccessToken,
  setNativeAuthInfo,
  hasSessionHint,
  setSessionHint,
  setSessionRestoreBlocked,
  wasRefreshUnanswered,
  validateFileSize,
  type SessionRestoreResult,
  wasSessionRefused,
  addPendingLogout,
  currentSessionId,
  UNKNOWN_SESSION,
} from "./common";
import {
  holdLogout,
  isLogoutUnconfirmed,
  LOGOUT_WAIT_MS,
  LogoutPendingError,
  settlePendingLogout,
} from "./pendingLogout";
import { getBrowserWebSocket, wsSend } from "./websocket";

// A sign-out from an earlier visit that the server has not heard of yet.
void settlePendingLogout();

type InvokeFn = typeof import("@tauri-apps/api/core").invoke;

/**
 * Native mode: call a Rust auth command and cache the session's auth info.
 * The caller names the command with a literal so `lint:tauri-commands` sees it.
 */
async function invokeNativeAuth<T>(
  call: (invoke: InvokeFn) => Promise<T>,
): Promise<T> {
  const { invoke } = await import("@tauri-apps/api/core");
  const result = await call(invoke);
  await loadNativeAuthInfo();
  return result;
}

/**
 * Native mode: Rust reports sign-in failures as plain strings
 * (`SessionError` Display). Give the ones the UI maps a code, so
 * `errorText()` treats them like the browser-mode `HttpError`s.
 */
export function nativeAuthError(error: unknown): unknown {
  const text = typeof error === "string" ? error : null;
  if (text === "Invalid username or password") {
    return new HttpError(401, text, "INVALID_CREDENTIALS");
  }
  if (text?.startsWith("Connection failed:")) {
    return new TypeError(text);
  }
  // Bare server codes (`SessionError::Server` displays the code), optionally
  // with `:<seconds>` from a Retry-After and `:{json}` with the extra error
  // fields (`ENROLL_CODE_WRONG::{"tries_left":2}`).
  const bare = text ? /^([A-Z][A-Z0-9_]*)(?::(\d*)(?::(\{.*\}))?)?$/s.exec(text) : null;
  if (bare) {
    const code = bare[1];
    let details: Record<string, unknown> = {};
    if (bare[3]) {
      try {
        const parsed: unknown = JSON.parse(bare[3]);
        if (parsed && typeof parsed === "object") details = parsed as Record<string, unknown>;
      } catch {
        details = {};
      }
    }
    return new HttpError(
      NATIVE_CODE_STATUS[code] ?? 400,
      code,
      code,
      details,
      bare[2] ? Number(bare[2]) : undefined,
    );
  }
  // A proxy or server failure without a JSON body (`SessionError::Server`).
  const status = text ? /^Server error \((\d{3})\)$/.exec(text) : null;
  if (status) return new HttpError(Number(status[1]), text!);
  return error;
}

/** Status for bare native codes whose fallback text depends on it. */
const NATIVE_CODE_STATUS: Partial<Record<string, number>> = {
  INVALID_CREDENTIALS: 401,
  INVALID_MFA: 401,
  REQUEST_FACTOR_INVALID: 401,
  ACCOUNT_BANNED: 403,
  // The step-up retry and the full-session dialog look for 403 (Fable m1,
  // Argon review 5 #2): Rust's bare codes carry no status.
  STEP_UP_REQUIRED: 403,
  FULL_SESSION_REQUIRED: 403,
  NOT_ADMIN: 403,
  KEY_DEVICE_REQUIRED: 403,
  ADMIN_TARGET_IS_ADMIN: 403,
  CANCEL_NOT_ALLOWED: 403,
  REPUDIATE_NOT_ALLOWED: 403,
  TOTP_UNAVAILABLE: 403,
  LOGIN_ATTEMPT_UNKNOWN: 404,
  ENROLLMENT_TOKEN_INVALID: 404,
  NO_PRE_SESSION_SECRET: 404,
  REGISTRATION_TICKET_INVALID: 404,
  USER_EXISTS: 409,
  EMAIL_TAKEN: 409,
  LOGIN_ATTEMPT_NOT_READY: 409,
  ACCOUNT_REQUEST_OPEN: 409,
  ACCOUNT_REQUEST_COMPLETED: 409,
  ACCOUNT_REQUEST_NOT_READY: 409,
  NO_INDEPENDENT_CANCELLER: 409,
  ENROLLMENT_LIMIT: 409,
  ENROLLMENT_STATE: 409,
  LAST_STRONG_AUTHENTICATOR: 409,
  LOGIN_ATTEMPT_ENDED: 410,
  ENROLLMENT_FAILED: 410,
  TOO_MANY_ATTEMPTS: 429,
  SERVICE_UNAVAILABLE: 503,
  KEYRING_UNAVAILABLE: 503,
};

/** Server codes the native SSO commands report as bare strings. */
const NATIVE_SSO_CODES = new Set([
  "OIDC_CLIENT_OUTDATED",
  "OIDC_HANDOFF_INVALID",
  "OIDC_PROVIDER_ERROR",
  "OIDC_EXCHANGE_FAILED",
  "OIDC_ACCOUNT_NOT_FOUND",
  "AUTH_METHOD_DISABLED",
  "IDENTITY_ALREADY_LINKED",
  "OIDC_LINK_INVALID",
]);

/**
 * Native mode: the SSO commands (`oidc_authorize`, `oidc_link_identity`)
 * fail with a bare server code; give it an `HttpError` code for `errorText()`
 * with `SSO_ERRORS`. Anything else goes through `nativeAuthError`.
 */
export function nativeSsoError(error: unknown): unknown {
  if (typeof error === "string" && NATIVE_SSO_CODES.has(error)) {
    return new HttpError(400, error, error);
  }
  return nativeAuthError(error);
}

/** Native mode: session-management request sent by Rust with the refresh token. */
export async function nativeSessionRequest<T>(
  method: string,
  path: string,
  body?: unknown,
): Promise<T> {
  const { invoke } = await import("@tauri-apps/api/core");
  try {
    return await invoke<T>("session_request", {
      method,
      path,
      body: body ?? null,
    });
  } catch (error) {
    // Rust ended the session (refresh token rejected during the request).
    if (String(error) === NATIVE_SESSION_EXPIRED) {
      expireNativeSession();
      throw error;
    }
    // /auth/me/password: Rust passes on the server's INVALID_CREDENTIALS text.
    if (error === "Invalid credentials") {
      throw new HttpError(401, error, "INVALID_CREDENTIALS");
    }
    // Bare codes with their fields (STEP_UP_REQUIRED, PASSWORD_REJECTED {reason}, …).
    const mapped = nativeAuthError(error);
    if (mapped instanceof HttpError && codeIs(mapped.code, "FULL_SESSION_REQUIRED")) reportFullSessionRequired();
    throw mapped;
  }
}

/**
 * Update the user's presence status (online, idle, dnd, offline). The removed "invisible" status is never sent; it falls back to online.
 */
export async function updateStatus(
  status: UserStatus,
): Promise<void> {
  // Map client status names to server enum values. The server accepts only
  // online, away and busy; anything else (offline, a stale invisible) is online.
  const statusMap: Record<string, string> = {
    online: "online",
    idle: "away",
    dnd: "busy",
  };
  const message = { type: "set_status", status: statusMap[status] ?? "online" };
  if (isTauri()) {
    await wsSend(message);
    return;
  }
  getBrowserWebSocket()?.send(JSON.stringify(message));
}

/**
 * Create an account (F8). Never a session: the answer names the account and
 * when its registration ticket ends (30 min). Browser: the ticket is the
 * `__Secure-kaiku_ticket` cookie; desktop: Rust keeps it.
 */
export async function register(
  serverUrl: string,
  username: string,
  password: string,
  email?: string,
  displayName?: string,
  setupCode?: string,
): Promise<RegistrationStarted> {
  if (isTauri()) {
    try {
      const { invoke } = await import("@tauri-apps/api/core");
      return await invoke<RegistrationStarted>("register", {
        request: {
          server_url: serverUrl,
          username,
          email,
          password,
          display_name: displayName,
          setup_code: setupCode,
        },
      });
    } catch (error) {
      throw nativeAuthError(error);
    }
  }

  browserState.serverUrl = serverUrl;
  localStorage.setItem("serverUrl", serverUrl);
  setSessionRestoreBlocked(false);

  return httpRequest<RegistrationStarted>("POST", "/auth/register", {
    username,
    password,
    email,
    display_name: displayName,
    setup_code: setupCode,
  });
}

export async function logout(): Promise<void> {
  if (isTauri()) {
    const { invoke } = await import("@tauri-apps/api/core");
    try {
      await invoke("logout");
    } finally {
      setNativeAuthInfo(null);
    }
    return;
  }

  const token = browserState.accessToken;
  // The server ended this tab's session itself: nothing left to sign out.
  if (token === null && wasSessionRefused()) {
    clearBrowserTokens();
    return;
  }

  // Signed out here at once, whatever the server does. The marker comes first:
  // a page closed while the request hangs stays signed out.
  const sessionId = currentSessionId() ?? UNKNOWN_SESSION;
  const base = (browserState.tokenServerUrl ?? browserState.serverUrl).replace(/\/+$/, "");
  addPendingLogout(sessionId);
  clearBrowserTokens();
  setSessionRestoreBlocked(true);
  setSessionHint(false);

  if (token !== null) holdLogout(sessionId, base, token);
  // A slow server does not keep the user waiting; the sign-out goes on.
  await Promise.race([
    settlePendingLogout(),
    new Promise<void>((resolve) => setTimeout(resolve, LOGOUT_WAIT_MS)),
  ]);
  if (isLogoutUnconfirmed(sessionId)) throw new LogoutPendingError();
}

/** `GET /auth/me` body; carries the C4 forced-change flag. */
type CurrentUserResponse = User & { password_change_required?: boolean };

/**
 * Ask the server whether the signed-in account still has to replace an
 * admin-issued temporary password (`GET /auth/me` stays allowed while it is
 * pending). Rejects when the request fails.
 */
export async function isPasswordChangePending(): Promise<boolean> {
  const me = await httpRequest<CurrentUserResponse>("GET", "/auth/me");
  return me?.password_change_required === true;
}

export async function getCurrentUser(): Promise<SessionRestoreResult> {
  if (isTauri()) {
    return invokeNativeAuth((invoke) =>
      invoke<SessionRestoreResult>("get_current_user"),
    );
  }

  // Browser mode - check if we have a token
  if (!browserState.accessToken) {
    // Try to refresh via HttpOnly cookie
    const hadSession = hasSessionHint();
    const refreshed = await refreshAccessToken();
    if (!refreshed) {
      // No answer is no refusal: keep the session and try again instead of
      // showing the sign-in form while the server restarts.
      const unreachable = hadSession && wasRefreshUnanswered();
      return { user: null, error_reason: unreachable ? "network_error" : null };
    }
  }

  try {
    const user = await httpRequest<CurrentUserResponse>("GET", "/auth/me");
    return {
      user,
      error_reason: null,
      password_change_required: user.password_change_required ?? false,
    };
  } catch (error) {
    const errorMessage = error instanceof Error ? error.message : String(error);
    console.warn(`[Auth] Failed to fetch current user: ${errorMessage}`);

    // Determine if this is an auth failure or other error
    const isAuthError =
      errorMessage.includes("401") ||
      errorMessage.includes("403") ||
      errorMessage.includes("Unauthorized") ||
      errorMessage.includes("Forbidden");

    const isJsonParseError =
      errorMessage.includes("invalid JSON") ||
      errorMessage.includes("Parse failed");

    // If JSON parse failed on what might be an auth response, assume auth failure
    // We cannot reliably determine auth state with malformed responses
    if (isJsonParseError && errorMessage.includes("HTTP")) {
      console.error(
        "[Auth] JSON parse error on HTTP response - cannot determine auth state, clearing tokens",
      );
      clearBrowserTokens();
      return { user: null, error_reason: null };
    }

    if (isAuthError) {
      console.log("[Auth] Token appears invalid, attempting refresh...");
      const refreshed = await refreshAccessToken();
      if (refreshed) {
        try {
          const user = await httpRequest<CurrentUserResponse>("GET", "/auth/me");
          return {
            user,
            error_reason: null,
            password_change_required: user.password_change_required ?? false,
          };
        } catch (retryError) {
          console.error("[Auth] Retry after refresh failed:", retryError);
          // Refresh didn't help, clear everything below
        }
      }
    }

    // Only clear tokens if we confirmed auth failure, not on network errors
    if (isAuthError) {
      console.warn("[Auth] Authentication failed, clearing session");
      clearBrowserTokens();
    } else {
      console.warn("[Auth] Non-auth error, keeping tokens for retry");
      // The session lives, only its profile did not arrive: try again.
      if (!(error instanceof HttpError) || error.status >= 500) {
        return { user: null, error_reason: "network_error" };
      }
    }

    return { user: null, error_reason: null };
  }
}

/** Update the current user's password. */
export async function updatePassword(
  current_password: string,
  new_password: string,
  revoke_others: boolean = false,
): Promise<{ success: boolean; message: string; revoked_count: number }> {
  if (isTauri()) {
    return nativeSessionRequest("POST", "/auth/me/password", {
      current_password,
      new_password,
      revoke_others,
    });
  }
  return fetchApi("/auth/me/password", {
    method: "POST",
    body: { current_password, new_password, revoke_others },
  });
}

// ============================================================================
// Session Management Commands
// ============================================================================

/**
 * List all active sessions for the current user.
 */
export async function listSessions(): Promise<SessionListResponse> {
  if (isTauri()) {
    return nativeSessionRequest<SessionListResponse>("GET", "/auth/sessions");
  }
  return fetchApi<SessionListResponse>("/auth/sessions");
}

/**
 * Revoke a specific session by ID.
 */
export async function revokeSession(sessionId: string): Promise<void> {
  if (isTauri()) {
    await nativeSessionRequest<unknown>("DELETE", `/auth/sessions/${sessionId}`);
    return;
  }
  await fetchApi<void>(`/auth/sessions/${sessionId}`, { method: "DELETE" });
}

/**
 * Revoke all sessions except the current one.
 */
export async function revokeAllOtherSessions(): Promise<RevokeAllResponse> {
  if (isTauri()) {
    return nativeSessionRequest<RevokeAllResponse>("DELETE", "/auth/sessions");
  }
  return fetchApi<RevokeAllResponse>("/auth/sessions", { method: "DELETE" });
}

// ============================================================================
// Linked external (OIDC) identities
// ============================================================================

/**
 * List the external identities linked to the current account.
 */
export async function listIdentities(): Promise<IdentityListResponse> {
  return fetchApi<IdentityListResponse>("/auth/me/identities");
}

/**
 * Unlink an external identity by ID.
 *
 * The server returns 409 when this would remove the only login method of a
 * passwordless account; the caller surfaces that message to the user.
 */
export async function unlinkIdentity(identityId: string): Promise<void> {
  await fetchApi<void>(`/auth/me/identities/${identityId}`, {
    method: "DELETE",
  });
}

/**
 * Start linking an additional external identity to the current account.
 *
 * Tauri: the native command runs the full flow (opens the system browser, waits
 * on a localhost callback) and resolves once the identity is linked.
 *
 * Browser: a top-level popup can't send the Bearer header the link-authorize
 * endpoint requires, so we fetch the provider URL as an authenticated XHR and
 * return it for the caller to open in a popup; an `oidc-link-callback`
 * postMessage from the server callback page then brings a one-time code, which
 * the caller redeems with `completeIdentityLink`.
 */
export async function linkIdentity(
  providerSlug: string,
): Promise<{ mode: "tauri" } | { mode: "browser"; authUrl: string }> {
  if (isTauri()) {
    const { invoke } = await import("@tauri-apps/api/core");
    try {
      // The native session knows its server; the webview names only the provider.
      await invoke("oidc_link_identity", { providerSlug });
    } catch (error) {
      throw nativeSsoError(error);
    }
    return { mode: "tauri" };
  }
  const resp = await fetchApi<{ url: string }>(
    `/auth/me/identities/authorize/${encodeURIComponent(providerSlug)}?response=json`,
  );
  return { mode: "browser", authUrl: resp.url };
}

/**
 * Browser: finish linking with the one-time code of the `oidc-link-callback`
 * message. The server links the identity only for the session that started the
 * flow; until this resolves, nothing is linked. (The desktop command does this
 * itself.)
 */
export async function completeIdentityLink(code: string): Promise<void> {
  await fetchApi<void>("/auth/me/identities/link", {
    method: "POST",
    body: { code },
  });
}

/**
 * True when linking failed because a system admin needs an elevated session
 * first (server code `ELEVATION_REQUIRED`, any casing, HTTP 403). The desktop command
 * reports the response body inside its error string.
 */
export function isElevationRequiredError(err: unknown): boolean {
  if (err instanceof HttpError) return codeIs(err.code, "ELEVATION_REQUIRED");
  const text = typeof err === "string" ? err : err instanceof Error ? err.message : "";
  return messageHasCode(text, "ELEVATION_REQUIRED");
}

// ============================================================================
// MFA Commands
// ============================================================================

export interface MfaSetupResponse {
  secret: string;
  qr_code_url: string;
}

export interface MfaVerifyResponse {
  success: boolean;
  message: string;
  backup_codes?: string[];
}

/** Setup MFA — returns TOTP secret and QR code URL. */
export async function mfaSetup(): Promise<MfaSetupResponse> {
  return httpRequest<MfaSetupResponse>("POST", "/auth/mfa/setup");
}

/** Verify MFA code (TOTP or backup). Returns backup codes on first verify. */
export async function mfaVerify(code: string): Promise<MfaVerifyResponse> {
  return httpRequest<MfaVerifyResponse>("POST", "/auth/mfa/verify", { code });
}

/** Disable MFA (requires valid TOTP or backup code). */
export async function mfaDisable(code: string): Promise<void> {
  await httpRequest<unknown>("POST", "/auth/mfa/disable", { code });
}

// ============================================================================
// Avatar upload
// ============================================================================

export async function uploadAvatar(file: File): Promise<User> {
  // Frontend validation
  const error = validateFileSize(file, "avatar");
  if (error) {
    console.warn("[uploadAvatar] Frontend validation failed:", error);
    throw new Error(error);
  }

  const { token, baseUrl } = await getUploadAuth();

  const headers: Record<string, string> = {};
  if (token) {
    headers["Authorization"] = `Bearer ${token}`;
  }

  const formData = new FormData();
  formData.append("avatar", file);

  const response = await fetch(`${baseUrl}/auth/me/avatar`, {
    method: "POST",
    headers,
    body: formData,
  });

  if (!response.ok) {
    let errorMessage = `Upload failed (HTTP ${response.status})`;

    try {
      const errorBody = await response.json();
      errorMessage = errorBody.message || errorBody.error || errorMessage;
    } catch (parseError) {
      console.warn(
        "[uploadAvatar] Failed to parse error response:",
        parseError,
      );
      errorMessage = response.statusText || errorMessage;
    }

    console.error("[uploadAvatar] Upload failed:", {
      status: response.status,
      error: errorMessage,
      fileSize: file.size,
      fileName: file.name,
    });

    throw new Error(errorMessage);
  }

  try {
    return await response.json();
  } catch (parseError) {
    console.error(
      "[uploadAvatar] Failed to parse success response:",
      parseError,
    );
    throw new Error("Server returned invalid response", { cause: parseError });
  }
}

// ============================================================================
// OIDC / SSO
// ============================================================================

/**
 * Fetch server settings (public, no auth required).
 * Used pre-login to determine available auth methods and OIDC providers.
 */
export async function fetchServerSettings(
  serverUrl: string,
): Promise<ServerSettings> {
  const baseUrl = serverUrl.replace(/\/+$/, "");
  // A server that answers from another address is not the one asked for: what
  // is typed next would go there.
  const resp = await fetch(`${baseUrl}/api/settings`, { redirect: "error" });
  if (!resp.ok) {
    throw new Error(`Failed to fetch server settings: ${resp.status}`);
  }
  return resp.json();
}

/**
 * Desktop OIDC command under its own attempt id: an abort of `signal`
 * cancels it in Rust (`oidc_cancel`), so a flow the user gave up opens no
 * browser, redeems nothing and keeps nothing (Argon review, part 7 #2).
 */
export async function invokeCancellableOidc<T>(
  run: (invoke: typeof import("@tauri-apps/api/core").invoke, attemptId: string) => Promise<T>,
  signal?: AbortSignal,
): Promise<T> {
  const { invoke } = await import("@tauri-apps/api/core");
  if (signal?.aborted) throw new HttpError(400, "OIDC_CANCELLED", "OIDC_CANCELLED");
  const attemptId = crypto.randomUUID();
  const onAbort = () => {
    void invoke("oidc_cancel", { attemptId }).catch(() => undefined);
  };
  signal?.addEventListener("abort", onAbort, { once: true });
  try {
    return await run(invoke, attemptId);
  } catch (error) {
    throw nativeSsoError(error);
  } finally {
    signal?.removeEventListener("abort", onAbort);
  }
}

/**
 * Initiate an SSO sign-in (F3 OIDC variant). Never a session by itself: the
 * answer is a `LoginStep`, confirmed by the phone or the TOTP step (C27).
 *
 * Tauri: Rust runs the browser flow and redeems the hand-off code; the
 * verifier stays in Rust. Returns { mode: "tauri", step }.
 *
 * Browser: returns the authorize URL for the popup, whose callback page posts
 * `oidc-callback {status, attempt}`. Returns { mode: "browser", authUrl }.
 */
export async function oidcAuthorize(
  serverUrl: string,
  providerSlug: string,
  /** Desktop: aborting cancels the Rust flow (`oidc_cancel`), browser: unused. */
  signal?: AbortSignal,
): Promise<
  | { mode: "tauri"; step: LoginStep }
  | { mode: "browser"; authUrl: string }
> {
  const baseUrl = serverUrl.replace(/\/+$/, "");

  if (isTauri()) {
    const raw = await invokeCancellableOidc(
      (invoke, attemptId) => invoke<unknown>("oidc_authorize", { serverUrl: baseUrl, providerSlug, attemptId }),
      signal,
    );
    return { mode: "tauri", step: decodeLoginStep(raw) };
  }

  // Browser: return the authorize endpoint URL for popup flow
  const authUrl = `${baseUrl}/auth/oidc/authorize/${encodeURIComponent(providerSlug)}`;
  return { mode: "browser", authUrl };
}
