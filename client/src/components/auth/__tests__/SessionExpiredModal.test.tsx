import { describe, it, expect, afterEach, vi } from "vitest";
import { render, screen, cleanup, fireEvent, waitFor } from "@solidjs/testing-library";
import { Router, Route } from "@solidjs/router";
import SessionExpiredModal from "../SessionExpiredModal";
import { authState, setAuthState } from "@/stores/auth";
import { browserState } from "@/lib/tauri/common";

afterEach(() => {
  cleanup();
  setAuthState({ sessionExpired: false, sessionEndReason: "expired" });
});

describe("SessionExpiredModal", () => {
  it("SESSION_REUSED shows the key-used-twice text", () => {
    setAuthState({ sessionExpired: true, sessionEndReason: "reused" });
    render(() => (
      <Router>
        <Route path="/" component={SessionExpiredModal} />
      </Router>
    ));
    expect(
      screen.getByText("A session was ended because its key was used twice. Sign in again to continue."),
    ).toBeTruthy();
  });

  it("Log in cleans up here and asks nothing of the server: the cookie may be another tab's sign-in", async () => {
    const fetchMock = vi.fn();
    vi.stubGlobal("fetch", fetchMock);
    browserState.accessToken = "token-of-the-other-tabs-session";
    setAuthState({ sessionExpired: true, sessionEndReason: "revoked" });
    render(() => (
      <Router>
        <Route path="*" component={SessionExpiredModal} />
      </Router>
    ));
    fireEvent.click(screen.getByRole("button", { name: "Log in" }));
    await waitFor(() => expect(authState.sessionExpired).toBe(false));
    expect(browserState.accessToken).toBeNull();
    expect(fetchMock).not.toHaveBeenCalled();
    vi.unstubAllGlobals();
  });
});
