/**
 * Open a web address outside the app: a new tab in the browser, the system
 * browser from the desktop app (its window opens no other windows, so
 * `window.open` does nothing there).
 */
import { isTauri } from "@/lib/tauri/common";

export async function openExternal(url: string): Promise<void> {
  if (!isTauri()) {
    window.open(url, "_blank");
    return;
  }
  const { open } = await import("@tauri-apps/plugin-shell");
  await open(url);
}
