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
 * computer. Rust has the same (`normalize_server_url`).
 */
function mayTalkTo(url: URL): boolean {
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
 * `mayTalkTo` for an address that was stored or configured, not typed: no
 * query, fragment or user info either.
 */
export function isAllowedServerAddress(address: string): boolean {
  const text = address.trim();
  if (hasOddCharacters(text) || hasUserInfo(text) || /[?#]/.test(text)) return false;
  try {
    return mayTalkTo(new URL(text));
  } catch {
    return false;
  }
}

/**
 * What a person typed, in the one spelling Rust uses too: scheme and host in
 * lower case, no default port, no trailing slash.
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
