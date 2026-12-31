/**
 * Open a web address outside the app: a new tab in the browser, the system
 * browser from the desktop app (its window opens no other windows, so
 * `window.open` does nothing there).
 */
import { externalAddress } from "@/lib/sanitizer";
import { isTauri } from "@/lib/tauri/common";

/** A file this page made itself (a download without a signed URL). */
function ownFile(url: string): string | null {
  return url.startsWith(`blob:${window.location.origin}/`) ? new URL(url).href : null;
}

export async function openExternal(url: string): Promise<void> {
  // What was checked is what is opened, not the text it was read from.
  const address = ownFile(url) ?? externalAddress(url);
  if (address === null) throw new Error("Not a web address");
  if (!isTauri()) {
    window.open(address, "_blank", "noopener,noreferrer");
    return;
  }
  const { open } = await import("@tauri-apps/plugin-shell");
  await open(address);
}
