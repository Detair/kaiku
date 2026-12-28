import { getServerUrl, isTauri } from "@/lib/tauri/common";

/**
 * The address for an `<img>` whose picture the server names by a path
 * (`/api/files/...`, a custom emoji's `image_url`).
 *
 * In the browser the page comes from the same server, so the path works as it
 * is. The desktop app's page has an address of its own and needs the
 * server's in front. Complete addresses (also `//host/...`) stay as they are.
 */
export function serverPicture(source: string | null | undefined): string | undefined {
  if (!source) return undefined;
  if (!/^\/(?!\/)/.test(source) || !isTauri()) return source;
  return `${getServerUrl().replace(/\/+$/, "")}${source}`;
}
