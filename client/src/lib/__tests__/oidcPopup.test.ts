import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { watchSsoPopup, reloadAfterSsoPopup, CLOSE_GRACE_MS } from "../oidcPopup";
import { isSessionRestoreBlocked, setSessionRestoreBlocked } from "../tauri/common";

const ORIGIN = window.location.origin;
const msg = (source: unknown) =>
  new MessageEvent("message", {
    origin: ORIGIN,
    source: source as MessageEventSource,
    data: { type: "oidc-callback", status: "confirmation_required", attempt: { attempt_id: "a1", state: "open" } },
  });

describe("watchSsoPopup", () => {
  let popup: { closed: boolean };
  let onResult: ReturnType<typeof vi.fn<(d: unknown) => void>>;
  let onError: ReturnType<typeof vi.fn<(code: string) => void>>;
  let onClosed: ReturnType<typeof vi.fn<() => void>>;
  let dispose: () => void;
  beforeEach(() => {
    vi.useFakeTimers();
    popup = { closed: false };
    onResult = vi.fn();
    onError = vi.fn();
    onClosed = vi.fn();
    dispose = watchSsoPopup({
      popup: popup as unknown as Window,
      expectedOrigin: ORIGIN,
      onResult,
      onError,
      onClosedWithoutResult: onClosed,
    });
  });
  afterEach(() => {
    dispose();
    vi.useRealTimers();
  });

  it("ignores a forged message from another same-origin window", () => {
    window.dispatchEvent(msg({}));
    expect(onResult).not.toHaveBeenCalled();
  });

  it("ignores a message from the popup with a foreign origin", () => {
    window.dispatchEvent(
      new MessageEvent("message", {
        origin: "https://evil.example",
        source: popup as unknown as MessageEventSource,
        data: { type: "oidc-callback", status: "totp_required", attempt: { attempt_id: "a1" } },
      }),
    );
    expect(onResult).not.toHaveBeenCalled();
  });

  it("ignores a token-style message from older servers (no LoginStep)", () => {
    window.dispatchEvent(
      new MessageEvent("message", {
        origin: window.location.origin,
        source: popup as unknown as MessageEventSource,
        data: { type: "oidc-callback", access_token: "tok" },
      }),
    );
    expect(onResult).not.toHaveBeenCalled();
  });

  it("accepts the message from the popup", () => {
    window.dispatchEvent(msg(popup));
    expect(onResult).toHaveBeenCalledTimes(1);
  });

  it("still delivers a message that arrives just after the popup closed", () => {
    popup.closed = true;
    vi.advanceTimersByTime(600);
    window.dispatchEvent(msg(popup));
    vi.advanceTimersByTime(CLOSE_GRACE_MS * 2);
    expect(onResult).toHaveBeenCalledTimes(1);
    expect(onClosed).not.toHaveBeenCalled();
  });

  it("reports closed-without-result once after the grace period", () => {
    popup.closed = true;
    vi.advanceTimersByTime(600);
    expect(onClosed).not.toHaveBeenCalled();
    vi.advanceTimersByTime(CLOSE_GRACE_MS + 100);
    expect(onClosed).toHaveBeenCalledTimes(1);
    window.dispatchEvent(msg(popup));
    expect(onResult).not.toHaveBeenCalled();
  });

  it("reports the code of a failed sign-in once, only from the popup", () => {
    const failed = (source: unknown) =>
      new MessageEvent("message", {
        origin: ORIGIN,
        source: source as MessageEventSource,
        data: { type: "oidc-callback", status: "error", error: "OIDC_ACCOUNT_NOT_FOUND" },
      });
    window.dispatchEvent(failed({}));
    expect(onError).not.toHaveBeenCalled();
    window.dispatchEvent(failed(popup));
    window.dispatchEvent(failed(popup));
    popup.closed = true;
    vi.advanceTimersByTime(5000);
    expect(onError).toHaveBeenCalledTimes(1);
    expect(onError).toHaveBeenCalledWith("OIDC_ACCOUNT_NOT_FOUND");
    expect(onResult).not.toHaveBeenCalled();
    expect(onClosed).not.toHaveBeenCalled();
  });

  it("stops everything when disposed", () => {
    dispose();
    popup.closed = true;
    vi.advanceTimersByTime(5000);
    window.dispatchEvent(msg(popup));
    expect(onClosed).not.toHaveBeenCalled();
    expect(onResult).not.toHaveBeenCalled();
  });
});

describe("reloadAfterSsoPopup", () => {
  it("lifts the logout's restore block, then reloads", () => {
    setSessionRestoreBlocked(true);
    const reload = vi.fn(() => expect(isSessionRestoreBlocked()).toBe(false));
    const original = window.location;
    Object.defineProperty(window, "location", { configurable: true, value: { ...original, reload } });
    try {
      reloadAfterSsoPopup();
    } finally {
      Object.defineProperty(window, "location", { configurable: true, value: original });
      setSessionRestoreBlocked(false);
    }
    expect(reload).toHaveBeenCalledTimes(1);
  });
});
