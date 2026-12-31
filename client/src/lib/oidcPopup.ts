/**
 * Browser SSO popup helpers of the sign-in view.
 *
 * The popup must be opened synchronously inside the click handler (before any
 * `await`), otherwise popup blockers reject it. It starts blank and is pointed
 * at the authorize URL once the server has answered.
 */

import { setSessionRestoreBlocked } from "@/lib/tauri/common";

let popupAttempt = 0;

/** Open the blank SSO window. Returns null when the browser blocked it. */
export function openBlankSsoPopup(name: string): Window | null {
  return window.open("about:blank", `${name}-${Date.now()}-${++popupAttempt}`, "width=600,height=700");
}

/**
 * The callback page's message (C27): the SSO sign-in's next step, with the
 * attempt cookie set. Never a token.
 */
export interface OidcCallbackData {
  type: "oidc-callback";
  status: string;
  attempt: unknown;
}

/** How long to keep listening after the popup closes (message vs close race). */
export const CLOSE_GRACE_MS = 1000;

/**
 * Wait for a callback page's postMessage. `onMessage` gets each message that
 * comes from `expectedOrigin` and was sent by `popup` itself (other same-origin
 * windows must not be able to inject a result); it calls `settle` when that was the
 * result. `onClosedWithoutResult` fires when the popup closed and no result
 * arrived within a short grace period (the callback posts its result and then
 * closes, so the close can be seen first). After either, nothing more is
 * listened to. Returns a disposer that stops all listening.
 */
export function watchPopup(opts: {
  popup: Window;
  expectedOrigin: string;
  onMessage: (data: unknown, settle: () => void) => void;
  onClosedWithoutResult: () => void;
}): () => void {
  let settled = false;
  let grace: ReturnType<typeof setTimeout> | undefined;
  const stop = () => {
    settled = true;
    clearInterval(timer);
    clearTimeout(grace);
    window.removeEventListener("message", handler);
  };
  const handler = (event: MessageEvent) => {
    if (settled) return;
    // Validate origin and sender to prevent token injection
    if (event.origin !== opts.expectedOrigin || event.source !== opts.popup) return;
    opts.onMessage(event.data, stop);
  };
  const timer = setInterval(() => {
    if (!opts.popup.closed) return;
    clearInterval(timer);
    grace = setTimeout(() => {
      if (settled) return;
      stop();
      opts.onClosedWithoutResult();
    }, CLOSE_GRACE_MS);
  }, 500);
  window.addEventListener("message", handler);
  return stop;
}

/**
 * `watchPopup` for the sign-in's callback page. `onResult` fires for a valid
 * next step, `onError` with the server's code when the page reports that the
 * sign-in failed; `onClosedWithoutResult` for example when an IdP severed
 * `window.opener`. At most one of the callbacks runs.
 */
export function watchSsoPopup(opts: {
  popup: Window;
  expectedOrigin: string;
  onResult: (data: OidcCallbackData) => void;
  onError: (code: string) => void;
  onClosedWithoutResult: () => void;
}): () => void {
  return watchPopup({
    popup: opts.popup,
    expectedOrigin: opts.expectedOrigin,
    onClosedWithoutResult: opts.onClosedWithoutResult,
    onMessage: (message, settle) => {
      const data = message as { type?: unknown; status?: unknown; attempt?: unknown; error?: unknown } | null;
      if (data?.type !== "oidc-callback") return;
      if (typeof data.status === "string" && data.attempt) {
        settle();
        opts.onResult(data as OidcCallbackData);
      } else if (typeof data.error === "string") {
        settle();
        opts.onError(data.error);
      }
    },
  });
}

/**
 * Reload after an SSO popup closed without a result (an IdP with COOP severs
 * `window.opener`, so the callback could not report back). The sign-in may
 * still have set the refresh cookie; the page-load session restore picks it
 * up. Clicking this is an explicit sign-in step, so it lifts the logout's
 * block on automatic restore first.
 */
export function reloadAfterSsoPopup(): void {
  setSessionRestoreBlocked(false);
  window.location.reload();
}
