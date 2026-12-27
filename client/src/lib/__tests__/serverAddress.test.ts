import { describe, it, expect } from "vitest";
import { normalizeServerAddress } from "../serverAddress";

describe("normalizeServerAddress", () => {
  it.each([
    ["chat.example.com", "https://chat.example.com"],
    ["  Chat.Example.com/  ", "https://chat.example.com"],
    ["https://chat.example.com/login?x=1#y", "https://chat.example.com"],
    ["chat.example.com:8443", "https://chat.example.com:8443"],
    ["https://chat.example.com.", "https://chat.example.com"],
    ["192.168.1.20", "https://192.168.1.20"],
    ["http://localhost:8080", "http://localhost:8080"],
  ])("%s becomes %s", (typed, url) => {
    expect(normalizeServerAddress(typed)).toEqual({ ok: true, url });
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
  ])("refuses %j as %s", (typed, problem) => {
    expect(normalizeServerAddress(typed)).toEqual({ ok: false, problem });
  });
});
