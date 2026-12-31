import { describe, it, expect } from "vitest";
import { isAllowedServerAddress, normalizeServerAddress } from "../serverAddress";

describe("normalizeServerAddress", () => {
  it.each([
    ["chat.example.com", "https://chat.example.com"],
    ["  Chat.Example.com/  ", "https://chat.example.com"],
    ["https://chat.example.com/login?x=1#y", "https://chat.example.com"],
    ["chat.example.com:8443", "https://chat.example.com:8443"],
    ["https://chat.example.com.", "https://chat.example.com"],
    ["192.168.1.20", "https://192.168.1.20"],
    ["http://localhost:8080", "http://localhost:8080"],
    ["HTTPS://Chat.Example.com:443", "https://chat.example.com"],
    ["http://[::1]:8080/", "http://[::1]:8080"],
  ])("%s becomes %s", (typed, url) => {
    expect(normalizeServerAddress(typed)).toEqual({ ok: true, url });
    // What it returns is allowed and stays as it is.
    expect(isAllowedServerAddress(url)).toBe(true);
    expect(normalizeServerAddress(url)).toEqual({ ok: true, url });
  });

  it.each([
    ["", "blank"],
    ["   ", "blank"],
    ["http://chat.example.com", "not_secure"],
    ["ftp://chat.example.com", "not_secure"],
    ["me:secret@chat.example.com", "malformed"],
    ["chat example.com", "malformed"],
    ["chat.example.com:99999", "malformed"],
    ["https://", "malformed"],
    ["https://@chat.example.com", "malformed"],
    ["chat.exa\tmple.com", "malformed"],
    ["chat.example.com\u0000", "malformed"],
    ["https:\\\\chat.example.com", "malformed"],
  ])("refuses %j as %s", (typed, problem) => {
    expect(normalizeServerAddress(typed)).toEqual({ ok: false, problem });
  });
});

describe("isAllowedServerAddress", () => {
  it.each([
    "https://chat.example.com",
    "https://chat.example.com:8443/kaiku",
    "HTTPS://Chat.Example.com/",
    "http://localhost:8080",
    "http://127.0.0.1:8080",
    "http://[::1]:8080",
  ])("allows %s", (address) => {
    expect(isAllowedServerAddress(address)).toBe(true);
  });

  it.each([
    "",
    "chat.example.com",
    "http://chat.example.com",
    "http://192.168.1.20:8080",
    "http://localhost.other.example",
    "http://127.0.0.1.nip.io",
    "http://localhost@chat.example.com",
    "ftp://chat.example.com",
    "javascript:void(0)",
    "https://name:word@chat.example.com",
    "https://@chat.example.com",
    "https://chat.example.com?x=1",
    "https://chat.example.com/?",
    "https://chat.example.com#x",
    "https://chat.example.com/#",
    "https://chat.exa\tmple.com",
    "https://chat.example.com/a\nb",
    "https:\\\\chat.example.com",
  ])("refuses %j", (address) => {
    expect(isAllowedServerAddress(address)).toBe(false);
  });
});
