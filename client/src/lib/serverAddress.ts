/**
 * The server address a person types into the desktop app. Same rules as the
 * Android app (`domain/ServerAddress.kt`): a bare host gets `https://`; path,
 * query and fragment are dropped; plain `http://` is refused, except to this
 * computer (a server under development).
 */

export type ServerAddressProblem = "blank" | "not_secure" | "malformed";
export type ServerAddress = { ok: true; url: string } | { ok: false; problem: ServerAddressProblem };

const LOCAL_HOSTS = ["localhost", "127.0.0.1", "[::1]"];

/**
 * The one rule for server addresses in the desktop app: https, or http to this
 * computer; never the app's own address on Windows. Rust has the same
 * (`is_allowed_server`).
 */
function mayTalkTo(url: URL): boolean {
  if (url.hostname.replace(/\.+$/, "") === "tauri.localhost") return false;
  return url.protocol === "https:" || (url.protocol === "http:" && LOCAL_HOSTS.includes(url.hostname));
}

/**
 * What the URL parser drops or repairs without a word (control characters,
 * whitespace, backslashes) is refused: the address would not be the one shown.
 */
function hasOddCharacters(text: string): boolean {
  return /[\s\\\p{Cc}]/u.test(text);
}

/** User info, also an empty one (`https://@host`), which the parser hides. */
function hasUserInfo(text: string): boolean {
  return (text.split("://")[1] ?? text).split(/[/?#]/)[0].includes("@");
}

/**
 * The one spelling of an address that was stored or configured, `null` if it
 * is none the app may talk to: scheme and host in lower case, no default port,
 * no trailing slash. A path and a trailing dot of the host stay; a query, a
 * fragment and user info are refused. The same as `normalize_server_url` in
 * Rust, which names stored logins after it.
 */
export function canonicalServerAddress(address: string): string | null {
  const text = address.trim();
  if (hasOddCharacters(text) || hasUserInfo(text) || /[?#]/.test(text)) return null;
  try {
    const url = new URL(text);
    return mayTalkTo(url) ? `${url.protocol}//${url.host}${url.pathname.replace(/\/+$/, "")}` : null;
  } catch {
    return null;
  }
}

export function isAllowedServerAddress(address: string): boolean {
  return canonicalServerAddress(address) !== null;
}

/**
 * What a person typed or pasted, cut down to the server: unlike a stored
 * address it loses its path (often that of a page) and a trailing dot. The
 * result is in the one spelling of `canonicalServerAddress`.
 */
export function normalizeServerAddress(input: string): ServerAddress {
  const text = input.trim();
  if (!text) return { ok: false, problem: "blank" };
  if (hasOddCharacters(text)) return { ok: false, problem: "malformed" };
  let url: URL;
  try {
    url = new URL(text.includes("://") ? text : `https://${text}`);
  } catch {
    return { ok: false, problem: "malformed" };
  }
  if (!mayTalkTo(url)) {
    return { ok: false, problem: "not_secure" };
  }
  if (!url.hostname || hasUserInfo(text)) return { ok: false, problem: "malformed" };
  // A trailing dot (fully qualified name) would be another origin.
  const host = url.hostname.replace(/\.$/, "");
  return { ok: true, url: `${url.protocol}//${host}${url.port ? `:${url.port}` : ""}` };
}
