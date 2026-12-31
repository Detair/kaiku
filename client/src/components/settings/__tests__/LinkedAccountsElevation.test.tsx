import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor } from "@solidjs/testing-library";

const linkIdentity = vi.hoisted(() => vi.fn());
const completeIdentityLink = vi.hoisted(() => vi.fn());
const native = vi.hoisted(() => ({ on: false }));
vi.mock("@/lib/tauri", () => ({
  listIdentities: vi.fn(async () => ({ identities: [] })),
  fetchServerSettings: vi.fn(async () => ({
    oidc_enabled: true,
    oidc_providers: [{ slug: "kc", display_name: "Keycloak", icon_hint: null }],
  })),
  getServerUrl: () => "https://chat.example",
  isTauri: () => native.on,
  linkIdentity: (...a: unknown[]) => linkIdentity(...a),
  completeIdentityLink: (...a: unknown[]) => completeIdentityLink(...a),
  isElevationRequiredError: (e: unknown) =>
    (e instanceof Error ? e.message : String(e)).toLowerCase().includes("elevation_required"),
  unlinkIdentity: vi.fn(),
}));
const stepUps = vi.hoisted(() => ({ seen: [] as unknown[], cancel: false }));
/** Like the real withStepUp: one new step-up and one retry on STEP_UP_REQUIRED. */
const isStepUpRequired = (err: unknown) => (err as { code?: unknown })?.code === "STEP_UP_REQUIRED";
vi.mock("@/lib/stepUp", async (orig) => {
  const actual = await orig<typeof import("@/lib/stepUp")>();
  return {
    ...actual,
    withStepUp: async (req: unknown, run: () => Promise<unknown>) => {
      stepUps.seen.push(req);
      if (stepUps.cancel) throw new actual.StepUpCancelled();
      try {
        return await run();
      } catch (err) {
        if (!isStepUpRequired(err)) throw err;
        stepUps.seen.push(req);
        return run();
      }
    },
  };
});
vi.mock("@/components/admin/ElevateDialog", () => ({
  default: (p: { onElevated?: () => void; onClose: () => void }) => (
    <button onClick={() => (p.onElevated?.(), p.onClose())}>elevate-now</button>
  ),
}));

import LinkedAccountsSection from "../LinkedAccountsSection";
import { setAuthState } from "@/stores/auth";
import { HttpError } from "@/lib/tauri/common";

const needsElevation = () => new Error("elevation_required");
// "Link Keycloak" asks for the `identity.link` step-up; the link starts from "Link now".
const clickLink = async () => {
  fireEvent.click(await screen.findByRole("button", { name: /Link Keycloak/ }));
  fireEvent.click(await screen.findByRole("button", { name: "Link now" }));
};
type FakePopup = { closed: boolean; close: ReturnType<typeof vi.fn>; location: { href: string } };
const fakePopup = (): FakePopup => ({ closed: false, close: vi.fn(), location: { href: "" } });
const popupStub = () => fakePopup() as unknown as Window;

describe("LinkedAccountsSection admin elevation", () => {
  beforeEach(() => {
    document.body.innerHTML = "";
    linkIdentity.mockReset();
    completeIdentityLink.mockReset();
    native.on = false;
    stepUps.seen.length = 0;
    stepUps.cancel = false;
    // Linking needs a full session (C27).
    setAuthState({ user: { id: "u1", username: "a", session: { id: "s1", assurance: "full" } } as never });
  });
  afterEach(() => vi.restoreAllMocks());

  it("does not retry on its own: shows Link now after elevation (desktop)", async () => {
    native.on = true;
    linkIdentity.mockRejectedValueOnce(needsElevation()).mockResolvedValueOnce({ mode: "tauri" });
    render(() => <LinkedAccountsSection />);
    // Desktop: the link starts inside the step-up (no popup gesture).
    fireEvent.click(await screen.findByRole("button", { name: /Link Keycloak/ }));
    fireEvent.click(await screen.findByRole("button", { name: "elevate-now" }));
    const now = await screen.findByRole("button", { name: "Link now" });
    expect(linkIdentity).toHaveBeenCalledTimes(1);
    fireEvent.click(now);
    await waitFor(() => expect(linkIdentity).toHaveBeenCalledTimes(2));
  });

  it("opens the provider popup only from the Link now click", async () => {
    const first = fakePopup();
    const second = fakePopup();
    const open = vi
      .spyOn(window, "open")
      .mockReturnValueOnce(first as unknown as Window)
      .mockReturnValueOnce(second as unknown as Window);
    linkIdentity
      .mockRejectedValueOnce(needsElevation())
      .mockResolvedValueOnce({ mode: "browser", authUrl: "https://idp/x" });
    render(() => <LinkedAccountsSection />);
    await clickLink();
    fireEvent.click(await screen.findByRole("button", { name: "elevate-now" }));
    const now = await screen.findByRole("button", { name: "Link now" });
    // The first click's placeholder was closed when elevation was required.
    expect(first.close).toHaveBeenCalled();
    expect(first.location.href).toBe("");
    fireEvent.click(now);
    expect(open).toHaveBeenCalledTimes(2);
    await waitFor(() => expect(second.location.href).toBe("https://idp/x"));
  });

  it("a second elevation_required shows an error instead of asking again", async () => {
    vi.spyOn(window, "open").mockImplementation(() => popupStub());
    linkIdentity.mockRejectedValue(needsElevation());
    render(() => <LinkedAccountsSection />);
    await clickLink();
    fireEvent.click(await screen.findByRole("button", { name: "elevate-now" }));
    fireEvent.click(await screen.findByRole("button", { name: "Link now" }));
    await waitFor(() => expect(screen.getByRole("alert")).toBeTruthy());
    expect(screen.queryByRole("button", { name: "elevate-now" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Link now" })).toBeNull();
  });

  it("a blocked popup shows an error and frees the button", async () => {
    vi.spyOn(window, "open").mockReturnValue(null);
    linkIdentity.mockResolvedValue({ mode: "browser", authUrl: "https://idp/x" });
    render(() => <LinkedAccountsSection />);
    await clickLink();
    await waitFor(() => expect(screen.getByRole("alert").textContent).toContain("blocked"));
    // Blocked before anything was asked of the server.
    expect(linkIdentity).not.toHaveBeenCalled();
    expect(
      (screen.getByRole("button", { name: /Link Keycloak/ }) as HTMLButtonElement).disabled,
    ).toBe(false);
  });

  it("a popup that never reports times out and frees the button", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const popup = popupStub();
      vi.spyOn(window, "open").mockReturnValue(popup);
      linkIdentity.mockResolvedValue({ mode: "browser", authUrl: "https://idp/x" });
      render(() => <LinkedAccountsSection />);
      await clickLink();
      await vi.advanceTimersByTimeAsync(121_000);
      await waitFor(() => expect(screen.getByRole("alert")).toBeTruthy());
      expect((popup as unknown as { close: () => void }).close).toHaveBeenCalled();
      expect(
        (screen.getByRole("button", { name: /Link Keycloak/ }) as HTMLButtonElement).disabled,
      ).toBe(false);
    } finally {
      vi.useRealTimers();
    }
  });

  // The callback page posts from the popup the component opened.
  const callback = (error_code: string, source: unknown = lastPopup()) =>
    window.dispatchEvent(
      new MessageEvent("message", {
        origin: "https://chat.example",
        source: source as MessageEventSource,
        data: { type: "oidc-link-callback", success: false, error_code },
      }),
    );
  const lastPopup = () => {
    const results = vi.mocked(window.open).mock.results;
    return results[results.length - 1]?.value as FakePopup | undefined;
  };

  it("opens the popup inside the click, before the authorize request resolves", async () => {
    const popup = fakePopup();
    vi.spyOn(window, "open").mockReturnValue(popup as unknown as Window);
    let resolve!: (v: unknown) => void;
    linkIdentity.mockReturnValue(new Promise((r) => (resolve = r)));
    render(() => <LinkedAccountsSection />);
    await clickLink();
    // Synchronously within the click: the request has not answered yet.
    expect(window.open).toHaveBeenCalledTimes(1);
    resolve({ mode: "browser", authUrl: "https://idp/x" });
    await waitFor(() => expect(popup.location.href).toBe("https://idp/x"));
  });

  it("closes the placeholder popup when the authorize request fails", async () => {
    const popup = fakePopup();
    vi.spyOn(window, "open").mockReturnValue(popup as unknown as Window);
    linkIdentity.mockRejectedValue(new Error("boom"));
    render(() => <LinkedAccountsSection />);
    await clickLink();
    await waitFor(() => expect(screen.getByRole("alert")).toBeTruthy());
    expect(popup.close).toHaveBeenCalled();
  });

  it("closes the placeholder popup when elevation is required first", async () => {
    const popup = fakePopup();
    vi.spyOn(window, "open").mockReturnValue(popup as unknown as Window);
    linkIdentity.mockRejectedValue(needsElevation());
    render(() => <LinkedAccountsSection />);
    await clickLink();
    await screen.findByRole("button", { name: "elevate-now" });
    expect(popup.close).toHaveBeenCalled();
  });

  it("after dispose the old attempt's timers never touch a new attempt's popup", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const first = fakePopup();
      const second = fakePopup();
      vi.spyOn(window, "open")
        .mockReturnValueOnce(first as unknown as Window)
        .mockReturnValueOnce(second as unknown as Window);
      linkIdentity.mockResolvedValue({ mode: "browser", authUrl: "https://idp/x" });
      const view = render(() => <LinkedAccountsSection />);
      await clickLink();
      await waitFor(() => expect(first.location.href).toBe("https://idp/x"));
      view.unmount();
      render(() => <LinkedAccountsSection />);
      await clickLink();
      await waitFor(() => expect(second.location.href).toBe("https://idp/x"));
      // Each attempt gets its own window name, so the browser never reuses one.
      const names = vi.mocked(window.open).mock.calls.map((c) => c[1]);
      expect(names[0]).not.toBe(names[1]);
      // The first component's ceiling would fire here; it must be gone.
      await vi.advanceTimersByTimeAsync(60_000);
      first.closed = true; // a stale poll would now report "closed"
      await vi.advanceTimersByTimeAsync(61_000);
      expect(first.close).not.toHaveBeenCalled();
      // The live attempt still times out on its own schedule.
      expect(second.close).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("dispose while authorize is pending: no navigation, no listener, no timers", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const popup = fakePopup();
      vi.spyOn(window, "open").mockReturnValue(popup as unknown as Window);
      const addListener = vi.spyOn(window, "addEventListener");
      let resolve!: (v: unknown) => void;
      linkIdentity.mockReturnValue(new Promise((r) => (resolve = r)));
      const view = render(() => <LinkedAccountsSection />);
      await clickLink();
      expect(window.open).toHaveBeenCalledTimes(1);
      view.unmount();
      expect(popup.close).toHaveBeenCalledTimes(1);
      resolve({ mode: "browser", authUrl: "https://idp/x" });
      await vi.advanceTimersByTimeAsync(0);
      expect(popup.location.href).toBe("");
      expect(addListener.mock.calls.filter((c) => c[0] === "message")).toHaveLength(0);
      expect(vi.getTimerCount()).toBe(0);
      await vi.advanceTimersByTimeAsync(121_000);
      expect(popup.close).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });

  it("ignores a callback message from another window", async () => {
    vi.spyOn(window, "open").mockReturnValue(popupStub());
    linkIdentity.mockResolvedValue({ mode: "browser", authUrl: "https://idp/x" });
    render(() => <LinkedAccountsSection />);
    await clickLink();
    await waitFor(() => expect(lastPopup()?.location.href).toBe("https://idp/x"));
    callback("ACCOUNT_BANNED", fakePopup());
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.queryByRole("alert")).toBeNull();
    callback("ACCOUNT_BANNED");
    await waitFor(() => expect(screen.getByRole("alert").textContent).toContain("suspended"));
  });

  it.each([
    ["LINK_SESSION_INVALID", "no longer valid"],
    ["ACCOUNT_BANNED", "suspended"],
    ["SERVICE_UNAVAILABLE", "try again later"],
    ["link_session_invalid", "no longer valid"],
    ["account_banned", "suspended"],
    ["service_unavailable", "try again later"],
  ])("maps the link callback error %s to text", async (code, text) => {
    vi.spyOn(window, "open").mockReturnValue(popupStub());
    linkIdentity.mockResolvedValue({ mode: "browser", authUrl: "https://idp/x" });
    render(() => <LinkedAccountsSection />);
    await clickLink();
    await waitFor(() => expect(window.open).toHaveBeenCalled());
    callback(code);
    await waitFor(() => expect(screen.getByRole("alert").textContent).toContain(text));
  });

  it.each(["elevation_required", "ELEVATION_REQUIRED"])("%s from the callback starts the elevate, Link now flow", async (code) => {
    vi.spyOn(window, "open").mockReturnValue(popupStub());
    linkIdentity.mockResolvedValue({ mode: "browser", authUrl: "https://idp/x" });
    render(() => <LinkedAccountsSection />);
    await clickLink();
    await waitFor(() => expect(window.open).toHaveBeenCalled());
    callback(code);
    expect(lastPopup()?.close).toHaveBeenCalled();
    fireEvent.click(await screen.findByRole("button", { name: "elevate-now" }));
    expect(await screen.findByRole("button", { name: "Link now" })).toBeTruthy();
  });

  /** Start a link in the browser and answer from its popup. */
  const linkUntilCallback = async (data: Record<string, unknown>) => {
    vi.spyOn(window, "open").mockReturnValue(popupStub());
    linkIdentity.mockResolvedValue({ mode: "browser", authUrl: "https://idp/x" });
    const tauri = await import("@/lib/tauri");
    vi.mocked(tauri.listIdentities).mockClear();
    render(() => <LinkedAccountsSection />);
    await clickLink();
    await waitFor(() => expect(lastPopup()?.location.href).toBe("https://idp/x"));
    window.dispatchEvent(
      new MessageEvent("message", {
        origin: "https://chat.example",
        source: lastPopup() as unknown as MessageEventSource,
        data: { type: "oidc-link-callback", provider_slug: "kc", ...data },
      }),
    );
    return vi.mocked(tauri.listIdentities);
  };
  const linkButton = () => screen.getByRole("button", { name: /Link(ing|\s+Keycloak)/ }) as HTMLButtonElement;

  it("redeems the callback's code and reports success only once the server has linked it", async () => {
    let answer!: () => void;
    completeIdentityLink.mockReturnValue(new Promise<void>((r) => (answer = r)));
    const list = await linkUntilCallback({ success: true, link_code: "one-time" });
    expect(completeIdentityLink).toHaveBeenCalledWith("one-time");
    expect(lastPopup()?.close).toHaveBeenCalled();
    // Not linked yet: the list is as loaded, the button still busy.
    expect(list).toHaveBeenCalledTimes(1);
    expect(linkButton().disabled).toBe(true);
    answer();
    await waitFor(() => expect(list).toHaveBeenCalledTimes(2));
    await waitFor(() => expect(linkButton().disabled).toBe(false));
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it.each([
    ["IDENTITY_ALREADY_LINKED", 409, "already linked"],
    ["OIDC_LINK_INVALID", 400, "start again"],
    ["ACCOUNT_BANNED", 403, "suspended"],
  ])("a refused completion (%s) is an error, not a link", async (code, status, text) => {
    completeIdentityLink.mockRejectedValue(new HttpError(status, code, code));
    const list = await linkUntilCallback({ success: true, link_code: "one-time" });
    await waitFor(() => expect(screen.getByRole("alert").textContent).toContain(text));
    expect(list).toHaveBeenCalledTimes(1);
    expect(linkButton().disabled).toBe(false);
  });

  it("a completion that needs elevation starts the elevate, Link now flow", async () => {
    completeIdentityLink.mockRejectedValue(new HttpError(403, "ELEVATION_REQUIRED", "ELEVATION_REQUIRED"));
    await linkUntilCallback({ success: true, link_code: "one-time" });
    expect(await screen.findByRole("button", { name: "elevate-now" })).toBeTruthy();
  });

  it("a success message without a code links nothing", async () => {
    await linkUntilCallback({ success: true });
    await waitFor(() => expect(screen.getByRole("alert").textContent).toContain("start again"));
    expect(completeIdentityLink).not.toHaveBeenCalled();
  });

  it("a code that arrives just after the popup closed still links", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const popup = fakePopup();
      vi.spyOn(window, "open").mockReturnValue(popup as unknown as Window);
      linkIdentity.mockResolvedValue({ mode: "browser", authUrl: "https://idp/x" });
      completeIdentityLink.mockResolvedValue(undefined);
      render(() => <LinkedAccountsSection />);
      await clickLink();
      await waitFor(() => expect(popup.location.href).toBe("https://idp/x"));
      popup.closed = true;
      await vi.advanceTimersByTimeAsync(600);
      expect(linkButton().disabled).toBe(true);
      window.dispatchEvent(
        new MessageEvent("message", {
          origin: "https://chat.example",
          source: popup as unknown as MessageEventSource,
          data: { type: "oidc-link-callback", success: true, link_code: "late" },
        }),
      );
      await waitFor(() => expect(linkButton().disabled).toBe(false));
      expect(completeIdentityLink).toHaveBeenCalledWith("late");
      await vi.advanceTimersByTimeAsync(121_000);
      expect(screen.queryByRole("alert")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("a popup closed without a code says that linking was cancelled", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    try {
      const popup = fakePopup();
      vi.spyOn(window, "open").mockReturnValue(popup as unknown as Window);
      linkIdentity.mockResolvedValue({ mode: "browser", authUrl: "https://idp/x" });
      render(() => <LinkedAccountsSection />);
      await clickLink();
      await waitFor(() => expect(popup.location.href).toBe("https://idp/x"));
      popup.closed = true;
      await vi.advanceTimersByTimeAsync(2_000);
      expect(screen.getByRole("alert").textContent).toBe("Linking was cancelled.");
      expect(linkButton().disabled).toBe(false);
      expect(completeIdentityLink).not.toHaveBeenCalled();
    } finally {
      vi.useRealTimers();
    }
  });

  it.each(["javascript:alert(1)", "data:text/html,x", "http://idp.example/x", "https://u:p@idp.example/x"])(
    "does not open %s in the popup",
    async (authUrl) => {
      const popup = fakePopup();
      vi.spyOn(window, "open").mockReturnValue(popup as unknown as Window);
      linkIdentity.mockResolvedValue({ mode: "browser", authUrl });
      render(() => <LinkedAccountsSection />);
      await clickLink();
      await waitFor(() => expect(screen.getByRole("alert")).toBeTruthy());
      expect(popup.location.href).toBe("");
      expect(popup.close).toHaveBeenCalled();
      expect(linkButton().disabled).toBe(false);
    },
  );

  it("says which link no longer signs in", async () => {
    const tauri = await import("@/lib/tauri");
    const entry = (id: string, provider_name: string, active?: boolean) => ({
      id, provider_slug: id, provider_name, active, email: null, created_at: "2026-11-01T00:00:00Z", last_used_at: null,
    });
    vi.mocked(tauri.listIdentities).mockResolvedValueOnce({
      identities: [entry("a", "Current", true), entry("b", "Moved", false), entry("c", "Older server")],
    } as never);
    render(() => <LinkedAccountsSection />);
    const hints = await screen.findAllByText("Not valid for signing in at the moment. If it stays that way, unlink it and link again.");
    expect(hints).toHaveLength(1);
    expect(hints[0]?.parentElement?.textContent).toContain("Moved");
    // It can still be unlinked.
    expect(screen.getByTitle("Unlink Moved")).toBeTruthy();
  });

  it("link asks for the identity.link step-up before anything starts", async () => {
    const open = vi.spyOn(window, "open").mockImplementation(() => popupStub());
    linkIdentity.mockResolvedValue({ mode: "browser", authUrl: "https://idp/x" });
    render(() => <LinkedAccountsSection />);
    fireEvent.click(await screen.findByRole("button", { name: /Link Keycloak/ }));
    await screen.findByRole("button", { name: "Link now" });
    expect(stepUps.seen).toEqual([{ action: "identity.link", target: "", targetLabel: "Keycloak" }]);
    expect(open).not.toHaveBeenCalled();
    expect(linkIdentity).not.toHaveBeenCalled();
  });

  it("a cancelled step-up starts no link and shows no error", async () => {
    stepUps.cancel = true;
    render(() => <LinkedAccountsSection />);
    fireEvent.click(await screen.findByRole("button", { name: /Link Keycloak/ }));
    await waitFor(() => expect(stepUps.seen).toHaveLength(1));
    expect(screen.queryByRole("button", { name: "Link now" })).toBeNull();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("an expired link grant asks to confirm again", async () => {
    vi.spyOn(window, "open").mockImplementation(() => popupStub());
    linkIdentity.mockRejectedValue(new HttpError(403, "STEP_UP_REQUIRED", "STEP_UP_REQUIRED"));
    render(() => <LinkedAccountsSection />);
    await clickLink();
    await waitFor(() => expect(screen.getByRole("alert").textContent).toBe("Please confirm this with a passkey first."));
  });

  it("unlink runs under the identity.unlink grant for that identity", async () => {
    const tauri = await import("@/lib/tauri");
    vi.mocked(tauri.listIdentities).mockResolvedValueOnce({
      identities: [
        {
          id: "0192f0c0-0000-7000-8000-0000000000aa",
          provider_slug: "kc",
          provider_name: "Keycloak",
          email: null,
          created_at: "2026-11-01T00:00:00Z",
          last_used_at: null,
        },
      ],
    } as never);
    vi.spyOn(window, "confirm").mockReturnValue(true);
    render(() => <LinkedAccountsSection />);
    fireEvent.click(await screen.findByTitle("Unlink Keycloak"));
    await waitFor(() => expect(tauri.unlinkIdentity).toHaveBeenCalledWith("0192f0c0-0000-7000-8000-0000000000aa"));
    expect(stepUps.seen).toEqual([
      { action: "identity.unlink", target: "0192f0c0-0000-7000-8000-0000000000aa", targetLabel: "Keycloak" },
    ]);
  });

  it("a chat-only session sees the links read-only (Argon review 3 #4)", async () => {
    setAuthState({ user: { id: "u1", username: "a", session: { id: "s1", assurance: "probation" } } as never });
    render(() => <LinkedAccountsSection />);
    await screen.findByText("No external accounts are linked to your profile.");
    expect(screen.queryByRole("button", { name: /Link Keycloak/ })).toBeNull();
  });

  it("an unlink refusal is worded, never the server's text (Fable m5)", async () => {
    const tauri = await import("@/lib/tauri");
    vi.mocked(tauri.listIdentities).mockResolvedValueOnce({
      identities: [
        { id: "0192f0c0-0000-7000-8000-0000000000aa", provider_slug: "kc", provider_name: "Keycloak", email: null, created_at: "2026-11-01T00:00:00Z", last_used_at: null },
      ],
    } as never);
    vi.mocked(tauri.unlinkIdentity).mockRejectedValueOnce(new HttpError(409, "server text: last method", "LAST_STRONG_AUTHENTICATOR"));
    vi.spyOn(window, "confirm").mockReturnValue(true);
    render(() => <LinkedAccountsSection />);
    fireEvent.click(await screen.findByTitle("Unlink Keycloak"));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).not.toContain("server text");
  });

  it("desktop: an expired link grant gets one new step-up and a retry (Argon review 3 #1)", async () => {
    native.on = true;
    linkIdentity
      .mockRejectedValueOnce(new HttpError(403, "STEP_UP_REQUIRED", "STEP_UP_REQUIRED"))
      .mockResolvedValueOnce({ mode: "tauri" });
    render(() => <LinkedAccountsSection />);
    fireEvent.click(await screen.findByRole("button", { name: /Link Keycloak/ }));
    await waitFor(() => expect(linkIdentity).toHaveBeenCalledTimes(2));
    expect(stepUps.seen).toHaveLength(2);
    expect(stepUps.seen[0]).toMatchObject({ action: "identity.link" });
    expect(screen.queryByRole("alert")).toBeNull();
  });
});
