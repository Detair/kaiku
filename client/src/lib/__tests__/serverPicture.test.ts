import { beforeEach, describe, expect, it, vi } from "vitest";

const env = vi.hoisted(() => ({ tauri: false }));
vi.mock("@/lib/tauri/common", () => ({
  isTauri: () => env.tauri,
  getServerUrl: () => "https://chat.example/",
}));

import { serverPicture } from "../serverPicture";

const PATH = "/api/files/avatars/u1/1.png";

describe("serverPicture", () => {
  beforeEach(() => {
    env.tauri = false;
  });

  it("puts the server's address in front of a server path in the desktop app", () => {
    env.tauri = true;
    expect(serverPicture(PATH)).toBe(`https://chat.example${PATH}`);
  });

  it("keeps a server path in the browser, where the page comes from the server", () => {
    expect(serverPicture(PATH)).toBe(PATH);
  });

  it("keeps complete addresses, and has none for a missing picture", () => {
    env.tauri = true;
    for (const complete of ["https://cdn.example/a.png", "//cdn.example/a.png", "blob:https://x/1", "data:image/png;base64,AA=="]) {
      expect(serverPicture(complete)).toBe(complete);
    }
    expect(serverPicture(null)).toBeUndefined();
    expect(serverPicture("")).toBeUndefined();
  });
});
