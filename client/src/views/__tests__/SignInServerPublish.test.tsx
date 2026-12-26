// The sign-in page names the server for the pages before a sign-in only
// once the desktop app's own server override is known; the registration
// page then talks to that server.
import { describe, it, expect, vi, afterEach, beforeEach } from "vitest";
import { render, screen, fireEvent, cleanup, waitFor } from "@solidjs/testing-library";
import { Router, Route } from "@solidjs/router";

const tauriMode = vi.hoisted(() => ({ on: true }));
const api = vi.hoisted(() => ({
  fetchServerSettings: vi.fn(),
  getDefaultServerUrl: vi.fn(),
  register: vi.fn(),
}));

vi.mock("@/lib/tauri", async () => {
  const passkeys = await vi.importActual<typeof import("@/lib/tauri/passkeys")>("@/lib/tauri/passkeys");
  return {
    oidcAuthorize: vi.fn(),
    createQrAttempt: vi.fn(),
    pollAttempt: vi.fn(() => new Promise(() => {})),
    cancelAttempt: vi.fn().mockResolvedValue(undefined),
    passwordLogin: vi.fn(),
    collectAttempt: vi.fn(),
    attemptTotp: vi.fn(),
    discardAdoptedSession: vi.fn(),
    fetchServerSettings: api.fetchServerSettings,
    getDefaultServerUrl: api.getDefaultServerUrl,
    passkeySignIn: vi.fn(() => new Promise(() => {})),
    PasskeyError: passkeys.PasskeyError,
  };
});
vi.mock("@/lib/tauri/settings", async (orig) => ({
  ...(await orig<object>()),
  getDefaultServerUrl: api.getDefaultServerUrl,
}));
vi.mock("@/lib/tauri/common", async () => {
  const actual = await vi.importActual<typeof import("@/lib/tauri/common")>("@/lib/tauri/common");
  return { ...actual, isTauri: () => tauriMode.on };
});
vi.mock("@/stores/auth", async (orig) => ({
  ...(await orig<object>()),
  register: api.register,
}));

import Login from "../Login";
import Register from "../Register";
import { forgetSignInServer, signInServer } from "@/lib/signInServer";
import { leaveFlow } from "@/stores/loginFlow";

const DEFAULT = "https://default.example";
const OVERRIDE = "https://own.server.test";
const KEY = "kaiku:sign-in-server";

function deferred<T>() {
  let resolve!: (v: T) => void;
  let reject!: (e: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function renderAt(path: string) {
  window.history.pushState({}, "", path);
  render(() => (
    <Router>
      <Route path="/login" component={Login} />
      <Route path="/register" component={Register} />
    </Router>
  ));
}

beforeEach(() => {
  tauriMode.on = true;
  vi.stubEnv("VITE_SERVER_URL", DEFAULT);
  api.fetchServerSettings.mockResolvedValue({
    oidc_enabled: false,
    oidc_providers: [],
    auth_methods: { local: true },
    registration_policy: "open",
    setup_code_required: false,
  });
  api.register.mockResolvedValue({ user_id: "u1", username: "alice", ticket_expires_at: "t" });
});

afterEach(async () => {
  cleanup();
  await leaveFlow();
  forgetSignInServer();
  vi.unstubAllEnvs();
  vi.clearAllMocks();
  window.history.pushState({}, "", "/");
});

describe("the sign-in page publishes its server", () => {
  it("desktop: nothing is published while the override is pending, then everything goes to the override", async () => {
    const override = deferred<string | null>();
    api.getDefaultServerUrl.mockReturnValue(override.promise);
    renderAt("/login");
    // The sign-in page has asked its build default for settings meanwhile.
    await waitFor(() => expect(api.fetchServerSettings).toHaveBeenCalledWith(DEFAULT));
    await new Promise((r) => setTimeout(r, 20));
    expect(sessionStorage.getItem(KEY)).toBeNull();
    // On to the registration page while the override is still pending.
    cleanup();
    api.fetchServerSettings.mockClear();
    renderAt("/register");
    await new Promise((r) => setTimeout(r, 20));
    expect(api.fetchServerSettings).not.toHaveBeenCalled();
    override.resolve(OVERRIDE);
    await waitFor(() => expect(api.fetchServerSettings).toHaveBeenCalledWith(OVERRIDE));
    fireEvent.input(await screen.findByTestId("register-username"), { target: { value: "alice" } });
    fireEvent.input(screen.getByTestId("register-password"), { target: { value: "a-good-password" } });
    fireEvent.input(screen.getByTestId("register-password-confirm"), { target: { value: "a-good-password" } });
    fireEvent.click(screen.getByTestId("register-submit"));
    await waitFor(() => expect(api.register).toHaveBeenCalled());
    expect(api.register.mock.calls[0][0]).toBe(OVERRIDE);
    expect(api.fetchServerSettings).not.toHaveBeenCalledWith(DEFAULT);
  });

  it("desktop: when asking for the override fails, the build default is published", async () => {
    api.getDefaultServerUrl.mockRejectedValue(new Error("no override"));
    renderAt("/login");
    await waitFor(() => expect(sessionStorage.getItem(KEY)).toBe(DEFAULT));
    expect(signInServer()).toBe(DEFAULT);
  });

  it("browser: the server is published at once", () => {
    tauriMode.on = false;
    vi.stubEnv("VITE_SERVER_URL", "");
    api.getDefaultServerUrl.mockReturnValue(new Promise(() => {}));
    renderAt("/login");
    expect(sessionStorage.getItem(KEY)).toBe(window.location.origin);
  });

  it("desktop: with no server known the registration page sends nothing", async () => {
    vi.stubEnv("VITE_SERVER_URL", "");
    api.getDefaultServerUrl.mockResolvedValue(null);
    renderAt("/register");
    fireEvent.input(await screen.findByTestId("register-username"), { target: { value: "alice" } });
    fireEvent.input(screen.getByTestId("register-password"), { target: { value: "a-good-password" } });
    fireEvent.input(screen.getByTestId("register-password-confirm"), { target: { value: "a-good-password" } });
    await new Promise((r) => setTimeout(r, 20));
    fireEvent.click(screen.getByTestId("register-submit"));
    expect(await screen.findByText("Registration failed. Please try again.")).toBeTruthy();
    expect(api.register).not.toHaveBeenCalled();
    expect(api.fetchServerSettings).not.toHaveBeenCalled();
  });
});
