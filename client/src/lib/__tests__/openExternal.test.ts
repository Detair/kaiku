import { describe, it, expect, vi, afterEach } from "vitest";

const tauriMode = vi.hoisted(() => ({ on: false }));
const shellOpen = vi.hoisted(() => vi.fn());
vi.mock("@/lib/tauri/common", () => ({ isTauri: () => tauriMode.on }));
vi.mock("@tauri-apps/plugin-shell", () => ({ open: shellOpen }));

import { openExternal } from "../openExternal";

afterEach(() => {
  vi.restoreAllMocks();
  shellOpen.mockReset();
});

describe("openExternal", () => {
  it("opens a tab in the browser", async () => {
    tauriMode.on = false;
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    await openExternal("https://chat.example.com/file");
    expect(open).toHaveBeenCalledWith("https://chat.example.com/file", "_blank", "noopener,noreferrer");
    expect(shellOpen).not.toHaveBeenCalled();
  });

  it("opens a file of this page, but nothing that is not a web address", async () => {
    tauriMode.on = false;
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    await openExternal("blob:https://chat.example.com/1");
    expect(open).toHaveBeenCalledTimes(1);
    await expect(openExternal("javascript:alert(1)")).rejects.toThrow();
    await expect(openExternal("/invite/abc")).rejects.toThrow();
    expect(open).toHaveBeenCalledTimes(1);
  });

  it("uses the system browser in the desktop app and reports a failure", async () => {
    tauriMode.on = true;
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    await openExternal("https://chat.example.com/file");
    expect(shellOpen).toHaveBeenCalledWith("https://chat.example.com/file");
    expect(open).not.toHaveBeenCalled();
    shellOpen.mockRejectedValue(new Error("no browser"));
    await expect(openExternal("https://chat.example.com/file")).rejects.toThrow("no browser");
  });
});
