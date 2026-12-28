import { describe, it, expect, vi } from "vitest";

vi.mock("@/lib/tauri/common", () => ({ getServerUrl: () => "https://chat.example.com" }));
import { extractInviteCode, isInviteForOtherServer } from "../invites";

describe("extractInviteCode", () => {
  it("extractInviteCode accepts a code and a link", () => {
    expect(extractInviteCode("AbCd1234")).toBe("AbCd1234");
    expect(extractInviteCode("  AbCd1234  ")).toBe("AbCd1234");
    expect(extractInviteCode("https://kaiku.example/invite/AbCd1234")).toBe("AbCd1234");
    expect(extractInviteCode("https://kaiku.example/invite/AbCd1234/?x=1")).toBe("AbCd1234");
  });

  it("accepts links with a fragment", () => {
    expect(extractInviteCode("https://kaiku.example/invite/AbCd1234#x")).toBe("AbCd1234");
    expect(extractInviteCode("https://kaiku.example/invite/AbCd1234?q=1#x")).toBe("AbCd1234");
    expect(extractInviteCode("https://kaiku.example/invite/AbCd1234/#x")).toBe("AbCd1234");
  });

  it("rejects empty and malformed input", () => {
    expect(extractInviteCode("")).toBeNull();
    expect(extractInviteCode("not a code!")).toBeNull();
    expect(extractInviteCode("https://kaiku.example/other/AbCd1234")).toBeNull();
  });
});

describe("isInviteForOtherServer", () => {
  it.each([
    ["https://other.example.com/invite/AbCd1234", true],
    ["other.example.com/invite/AbCd1234", true],
    ["https://chat.example.com.evil.test/invite/AbCd1234", true],
    ["https://Chat.Example.com/invite/AbCd1234?x=1", false],
    ["chat.example.com/invite/AbCd1234", false],
    ["//other.example.com/invite/AbCd1234", true],
    ["https://chat.example.com:9443/invite/AbCd1234", true],
    ["https://exa mple/invite/AbCd1234", true],
    ["/invite/AbCd1234", false],
    ["AbCd1234", false],
    ["", false],
  ])("%s: %s", (input, other) => {
    expect(isInviteForOtherServer(input)).toBe(other);
  });
});
