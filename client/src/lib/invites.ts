import { getServerUrl } from "@/lib/tauri/common";

/**
 * Extract an invite code from either a bare code or a link ending in
 * `/invite/<code>` (trailing slash and query string allowed).
 * Returns null if the input matches neither.
 */
export function extractInviteCode(input: string): string | null {
  const trimmed = input.trim();
  if (!trimmed) return null;

  const urlMatch = trimmed.match(/\/invite\/([A-Za-z0-9]+)\/?(?:[?#].*)?$/);
  if (urlMatch) return urlMatch[1];

  if (/^[A-Za-z0-9]{8,16}$/.test(trimmed)) return trimmed;

  return null;
}

/**
 * Whether the input is a link to another server than the one signed in to.
 * Its code is of no use here and must not be sent to this server. A bare code
 * says nothing about its server.
 */
export function isInviteForOtherServer(input: string): boolean {
  const link = input.trim();
  if (!link.includes("/invite/") || link.startsWith("/")) return false;
  try {
    const url = new URL(/^[a-z][a-z0-9+.-]*:\/\//i.test(link) ? link : `https://${link}`);
    // The port may differ: in development the page and the server have their own.
    return url.hostname !== new URL(getServerUrl()).hostname;
  } catch {
    return false;
  }
}
