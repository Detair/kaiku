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
  // A path of this server, not `//host/...`.
  if (!link.includes("/invite/") || /^\/(?!\/)/.test(link)) return false;
  try {
    const server = new URL(getServerUrl());
    const url = new URL(/^([a-z][a-z0-9+.-]*:)?\/\//i.test(link) ? link : `//${link}`, server);
    // In development the page has its own port, and links name the page.
    return url.origin !== server.origin && url.origin !== window.location.origin;
  } catch {
    return true;
  }
}
