/**
 * Open a web address outside the app: a new tab in the browser, the system
 * browser from the desktop app (its window opens no other windows, so
 * `window.open` does nothing there).
 */
import { externalAddress } from "@/lib/sanitizer";
import { isTauri } from "@/lib/tauri/common";

export async function openExternal(url: string): Promise<void> {
  // `blob:` is a file this page made itself (a download without a signed URL).
  if (!url.startsWith("blob:") && externalAddress(url) === null) {
    throw new Error("Not a web address");
  }
  if (!isTauri()) {
    window.open(url, "_blank", "noopener,noreferrer");
    return;
  }
  const { open } = await import("@tauri-apps/plugin-shell");
  await open(url);
}
