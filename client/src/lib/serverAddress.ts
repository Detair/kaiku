/**
 * The server address a person types into the desktop app. Same rules as the
 * Android app (`domain/ServerAddress.kt`): a bare host gets `https://`; path,
 * query and fragment are dropped; plain `http://` is refused, except to this
 * computer (a server under development).
 */

export type ServerAddressProblem = "blank" | "not_secure" | "malformed";
export type ServerAddress = { ok: true; url: string } | { ok: false; problem: ServerAddressProblem };

const LOCAL_HOSTS = ["localhost", "127.0.0.1", "[::1]"];

export function normalizeServerAddress(input: string): ServerAddress {
  const text = input.trim();
  if (!text) return { ok: false, problem: "blank" };
  if (/\s|\\/.test(text)) return { ok: false, problem: "malformed" };
  let url: URL;
  try {
    url = new URL(text.includes("://") ? text : `https://${text}`);
  } catch {
    return { ok: false, problem: "malformed" };
  }
  const local = LOCAL_HOSTS.includes(url.hostname);
  if (url.protocol !== "https:" && !(url.protocol === "http:" && local)) {
    return { ok: false, problem: "not_secure" };
  }
  if (!url.hostname || url.username || url.password) return { ok: false, problem: "malformed" };
  // A trailing dot (fully qualified name) would be another origin.
  const host = url.hostname.replace(/\.$/, "");
  return { ok: true, url: `${url.protocol}//${host}${url.port ? `:${url.port}` : ""}` };
}
