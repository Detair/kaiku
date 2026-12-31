// One sign-in choice at a time (Codex review M1, Argon 9 #3, 10 #4): a late
// SSO result for a choice the user left is never applied, its attempt is
// cancelled, and its desktop flow is cancelled in Rust.
import { describe, it, expect, vi, afterEach, beforeEach } from "vitest";
import { render, screen, fireEvent, cleanup, waitFor } from "@solidjs/testing-library";
import { Router, Route } from "@solidjs/router";

const tauriMode = vi.hoisted(() => ({ on: true }));
const api = vi.hoisted(() => ({
  oidcAuthorize: vi.fn(),
  createQrAttempt: vi.fn(),
  pollAttempt: vi.fn(),
  cancelAttempt: vi.fn(),
  passwordLogin: vi.fn(),
  register: vi.fn(),
}));

vi.mock("@/lib/tauri", async () => {
  const passkeys = await vi.importActual<typeof import("@/lib/tauri/passkeys")>("@/lib/tauri/passkeys");
  return {
    ...api,
    collectAttempt: vi.fn(),
    attemptTotp: vi.fn(),
    discardAdoptedSession: vi.fn(),
    fetchServerSettings: vi.fn().mockResolvedValue({
      oidc_enabled: true,
      oidc_providers: [{ slug: "kc", display_name: "Keycloak", icon_hint: null }],
      auth_methods: { local: true },
      registration_policy: "open",
    }),
    getDefaultServerUrl: vi.fn().mockResolvedValue(null),
    passkeySignIn: vi.fn(() => new Promise(() => {})),
    PasskeyError: passkeys.PasskeyError,
  };
});
vi.mock("@/lib/tauri/common", async () => {
  const actual = await vi.importActual<typeof import("@/lib/tauri/common")>("@/lib/tauri/common");
  return { ...actual, isTauri: () => tauriMode.on };
});

import Login from "../Login";
import Register from "../Register";
import { leaveFlow, loginFlow } from "@/stores/loginFlow";
import { beginSignInChoice, loginWithPasskey, setAuthState } from "@/stores/auth";
import { forgetSignInServer, setSignInServer } from "@/lib/signInServer";

const SSO_ATTEMPT = "66666666-6666-4666-8666-666666666666";
const QR_ATTEMPT = "55555555-5555-4555-8555-555555555555";

function ssoStep() {
  return {
    status: "confirmation_required",
    attempt: {
      attempt_id: SSO_ATTEMPT,
      kind: "oidc",
      state: "open",
      expires_at: new Date(Date.now() + 600_000).toISOString(),
      qr: { payload: "kaiku://login/v1?o=x&t=b", expires_at: "" },
      totp_available: false,
    },
  };
}

function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((r) => (resolve = r));
  return { promise, resolve };
}

beforeEach(() => {
  tauriMode.on = true;
  for (const f of Object.values(api)) f.mockReset();
  api.cancelAttempt.mockResolvedValue(undefined);
  api.pollAttempt.mockReturnValue(new Promise(() => {}));
});

afterEach(async () => {
  cleanup();
  forgetSignInServer();
  localStorage.removeItem("kaiku:last-server");
  await leaveFlow();
  setAuthState({ error: null, isLoading: false, user: null });
});

async function renderAt(path: string) {
  // The desktop reaches the register page from the sign-in page, which has
  // named its server by then (the page's own origin is never a server).
  if (path === "/register") setSignInServer("https://chat.example.com");
  else if (tauriMode.on) localStorage.setItem("kaiku:last-server", "https://chat.example.com");
  window.history.pushState({}, "", path);
  render(() => (
    <Router>
      <Route path="/login" component={Login} />
      <Route path="/register" component={Register} />
    </Router>
  ));
}

describe("one sign-in choice at a time", () => {
  it.each(["Sign in with your phone", "Sign in with passkey", "Continue with Keycloak"])(
    "%s forgets a typed password",
    async (name) => {
      api.oidcAuthorize.mockReturnValue(new Promise(() => {}));
      api.createQrAttempt.mockRejectedValue(new Error("offline"));
      await renderAt("/login");
      const user = await screen.findByLabelText("Username");
      fireEvent.submit(user.closest("form")!); // unfolds the password
      const password = screen.getByLabelText("Password") as HTMLInputElement;
      fireEvent.input(password, { target: { value: "typed" } });
      expect(password.value).toBe("typed");

      fireEvent.click(await screen.findByRole("button", { name }));

      await waitFor(() => expect((screen.getByLabelText("Password") as HTMLInputElement).value).toBe(""));
    },
  );

  it("a late SSO result after choosing the phone is dropped and its attempt cancelled", async () => {
    const sso = deferred<unknown>();
    api.oidcAuthorize.mockReturnValue(sso.promise);
    api.createQrAttempt.mockResolvedValue({
      attempt_id: QR_ATTEMPT,
      kind: "qr",
      state: "open",
      expires_at: new Date(Date.now() + 600_000).toISOString(),
      qr: { payload: "kaiku://login/v1?o=x&t=a", expires_at: "" },
      totp_available: false,
    });
    await renderAt("/login");
    fireEvent.click(await screen.findByRole("button", { name: /Continue with Keycloak/ }));
    await waitFor(() => expect(api.oidcAuthorize).toHaveBeenCalled());
    const signal = api.oidcAuthorize.mock.calls[0][2] as AbortSignal;
    fireEvent.click(screen.getByRole("button", { name: "Sign in with your phone" }));
    await screen.findByRole("heading", { name: "Sign in with your phone" });
    // The SSO wait was cancelled at once (desktop: oidc_cancel).
    expect(signal.aborted).toBe(true);
    sso.resolve({ mode: "tauri", step: ssoStep() });
    await waitFor(() => expect(api.cancelAttempt).toHaveBeenCalledWith(SSO_ATTEMPT));
    const f = loginFlow();
    expect(f.step).toBe("qr");
    expect(f.step === "qr" && f.attempt.attempt_id).toBe(QR_ATTEMPT);
  });

  it("a passkey sign-in begun during a phone sign-in makes the phone run stale (Flash r3 p2 #2)", async () => {
    const poll = deferred<unknown>();
    api.pollAttempt.mockReturnValue(poll.promise);
    api.createQrAttempt.mockResolvedValue({
      attempt_id: QR_ATTEMPT,
      kind: "qr",
      state: "open",
      expires_at: new Date(Date.now() + 600_000).toISOString(),
      qr: { payload: "kaiku://login/v1?o=x&t=a", expires_at: "" },
      totp_available: false,
    });
    await renderAt("/login");
    fireEvent.click(await screen.findByRole("button", { name: "Sign in with your phone" }));
    await screen.findByRole("heading", { name: "Sign in with your phone" });
    await waitFor(() => expect(api.pollAttempt).toHaveBeenCalled());
    // Another caller's passkey sign-in (the ceremony stays open).
    void loginWithPasskey("https://chat.example.com", {
      mediation: "optional",
      signal: new AbortController().signal,
    }).catch(() => undefined);
    const tauri = await import("@/lib/tauri");
    const wantedAtCollect: boolean[] = [];
    vi.mocked(tauri.collectAttempt).mockImplementation(async (_id: string, wanted?: () => boolean) => {
      wantedAtCollect.push(wanted?.() ?? true);
      return new Promise(() => {});
    });
    // The phone approves while the passkey sheet is open.
    poll.resolve({ attempt_id: QR_ATTEMPT, kind: "qr", state: "approved", expires_at: "", qr: null, totp_available: false });
    await new Promise((r) => setTimeout(r, 20));
    // Nothing collects the phone's session for a run that is no longer wanted.
    expect(wantedAtCollect.every((w) => !w)).toBe(true);
  });

  it("an SSO result for a page the user left is dropped", async () => {
    const sso = deferred<unknown>();
    api.oidcAuthorize.mockReturnValue(sso.promise);
    await renderAt("/login");
    fireEvent.click(await screen.findByRole("button", { name: /Continue with Keycloak/ }));
    await waitFor(() => expect(api.oidcAuthorize).toHaveBeenCalled());
    const signal = api.oidcAuthorize.mock.calls[0][2] as AbortSignal;
    cleanup();
    expect(signal.aborted).toBe(true);
    sso.resolve({ mode: "tauri", step: ssoStep() });
    await waitFor(() => expect(api.cancelAttempt).toHaveBeenCalledWith(SSO_ATTEMPT));
    expect(loginFlow().step).toBe("form");
  });

  async function startPasswordSignUp() {
    const reg = deferred<unknown>();
    api.register.mockReturnValue(reg.promise);
    await renderAt("/register");
    fireEvent.input(await screen.findByTestId("register-username"), { target: { value: "alice" } });
    fireEvent.input(screen.getByTestId("register-password"), { target: { value: "a-good-password" } });
    fireEvent.input(screen.getByTestId("register-password-confirm"), { target: { value: "a-good-password" } });
    fireEvent.click(screen.getByTestId("register-submit"));
    await waitFor(() => expect(api.register).toHaveBeenCalled());
    return reg;
  }
  const registered = {
    user_id: "u1",
    username: "alice",
    ticket_expires_at: new Date(Date.now() + 1_800_000).toISOString(),
  };

  it("Register: a password sign-up answered after another sign-in choice never navigates (Codex r3 M1)", async () => {
    // The page's own SSO buttons are disabled while it registers; any other
    // choice (the sign-in page's SSO, phone, passkey) begins a new one.
    const reg = await startPasswordSignUp();
    beginSignInChoice();
    reg.resolve(registered);
    await new Promise((r) => setTimeout(r, 20));
    expect(window.location.pathname).toBe("/register");
  });

  it("Register: a password sign-up answered after leaving the page never navigates", async () => {
    const reg = await startPasswordSignUp();
    cleanup();
    reg.resolve(registered);
    await new Promise((r) => setTimeout(r, 20));
    expect(window.location.pathname).toBe("/register");
  });

  it("Register: a password sign-up that is still current goes on to the bind step", async () => {
    const reg = await startPasswordSignUp();
    reg.resolve(registered);
    await waitFor(() => expect(window.location.pathname).toBe("/register/bind"));
  });
});
