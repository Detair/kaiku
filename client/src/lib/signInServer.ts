/**
 * The server of the flows that run without a session (Codex review M3):
 * recovery, "Secure my account", the request client after a restart.
 *
 * On the desktop a fresh start has no session, so the transport knows no
 * server; the sign-in page's choice (the address the person entered, the
 * server used last or the native override `get_default_server_url`) is kept
 * here for this run. A signed-in
 * account always uses its own session's server instead, and nothing here
 * changes where the session's bearer goes.
 */

import { getServerUrl, isTauri, LAST_SERVER_KEY } from "@/lib/tauri/common";
import { isAllowedServerAddress } from "@/lib/serverAddress";
import { getDefaultServerUrl } from "@/lib/tauri/settings";

const KEY = "kaiku:sign-in-server";
let chosen: string | null = null;

function baseOf(url: string): string {
  return url.trim().replace(/\/+$/, "");
}

/**
 * An http(s) server, never the desktop app's own origin (`tauri://localhost`,
 * `http://tauri.localhost` on Windows; Flash r3 p1 #3). The desktop app also
 * takes only an address its server rule allows, wherever it came from (the
 * server used last, the native override, the build default).
 */
function isHttpUrl(url: string | null | undefined): url is string {
  if (!url || !/^https?:\/\//i.test(url)) return false;
  if (isTauri() && !isAllowedServerAddress(url)) return false;
  let host: string;
  try {
    host = new URL(url).hostname;
  } catch {
    return false;
  }
  return host !== "tauri.localhost" && !(isTauri() && sameOrigin(url));
}

function sameOrigin(url: string): boolean {
  try {
    return typeof window !== "undefined" && new URL(url).origin === window.location.origin;
  } catch {
    return false;
  }
}

/** The sign-in page names the server it signs in to (also the native override). */
export function setSignInServer(url: string): void {
  if (!isHttpUrl(url)) return;
  chosen = baseOf(url);
  try {
    sessionStorage.setItem(KEY, chosen);
  } catch {
    // Storage blocked: the in-memory choice still holds for this run.
  }
}

/** Desktop: the server the app used last, `""` when there is none. */
export function lastServer(): string {
  if (!isTauri()) return "";
  try {
    const v = localStorage.getItem(LAST_SERVER_KEY);
    return isHttpUrl(v) ? baseOf(v) : "";
  } catch {
    return "";
  }
}

/** Desktop: the person named this server; the next start offers it again. */
export function chooseServer(url: string): void {
  if (!isHttpUrl(url)) return;
  setSignInServer(url);
  try {
    localStorage.setItem(LAST_SERVER_KEY, baseOf(url));
  } catch {
    // Storage blocked: the choice holds for this run.
  }
}

/** Forget the choice (tests; a new app start forgets it too). */
export function forgetSignInServer(): void {
  chosen = null;
  try {
    sessionStorage.removeItem(KEY);
  } catch {
    // Storage blocked: nothing was stored.
  }
}

function stored(): string | null {
  try {
    const v = sessionStorage.getItem(KEY);
    return isHttpUrl(v) ? v : null;
  } catch {
    return null;
  }
}

/**
 * What the sign-in page starts with: on the desktop the server used last,
 * then the build-time default (development builds only); in a browser its own
 * http(s) origin, on the desktop nothing (`""`: the page asks for a server).
 */
export function initialServer(): string {
  const last = lastServer();
  if (last) return last;
  const env = import.meta.env.VITE_SERVER_URL as string | undefined;
  if (isHttpUrl(env)) return baseOf(env);
  if (typeof window === "undefined") return "";
  const origin = window.location.origin;
  return isHttpUrl(origin) ? origin : "";
}

/**
 * The server for a pre-session flow now: the session's own server when
 * `signedIn`, else the sign-in page's choice; then in the browser the build
 * default (what the sign-in page starts with), on the desktop the
 * transport's server or the build default. Never the desktop app's own
 * origin; `""` when nothing is known (the pages then send nothing).
 */
export function signInServer(signedIn = false): string {
  const session = getServerUrl();
  if (signedIn && isHttpUrl(session)) return baseOf(session);
  const choice = chosen ?? stored();
  if (choice) return choice;
  if (!isTauri()) {
    const fallback = initialServer();
    if (fallback) return fallback;
  }
  if (isHttpUrl(session)) return baseOf(session);
  return initialServer();
}

/** Like `signInServer`, also asking for the native override when nothing was chosen yet. */
export async function resolveSignInServer(signedIn = false): Promise<string> {
  if (!signedIn && !chosen && !stored() && isTauri()) {
    try {
      const override = await getDefaultServerUrl();
      if (isHttpUrl(override)) setSignInServer(override);
    } catch {
      // No override: the build default below.
    }
  }
  return signInServer(signedIn);
}
