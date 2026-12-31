import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, fireEvent, cleanup, waitFor } from "@solidjs/testing-library";
import { Router, Route, useLocation } from "@solidjs/router";

const mocks = vi.hoisted(() => ({ register: vi.fn(), settings: vi.fn() }));

vi.mock("@/lib/tauri", () => ({
  fetchServerSettings: mocks.settings,
}));
vi.mock("@/stores/auth", async (orig) => ({
  ...(await orig<object>()),
  register: mocks.register,
}));

import Register from "../Register";
import { forgetSignInServer, setSignInServer } from "@/lib/signInServer";
import { HttpError } from "@/lib/tauri/common";

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
  forgetSignInServer();
  window.history.pushState({}, "", "/");
});

function Landing() {
  const location = useLocation();
  return <div data-testid="landed">{location.pathname + location.search}</div>;
}

async function registerAs(search: string): Promise<void> {
  mocks.settings.mockResolvedValue({
    oidc_enabled: false,
    oidc_providers: [],
    auth_methods: { local: true },
    registration_policy: "open",
  });
  mocks.register.mockResolvedValue({ user_id: "u1", username: "newbie", ticket_expires_at: "2026-11-03T12:30:00Z" });
  window.history.pushState({}, "", "/register" + search);
  render(() => (
    <Router>
      <Route path="/register" component={Register} />
      <Route path="*" component={Landing} />
    </Router>
  ));
  fireEvent.input(await screen.findByTestId("register-username"), { target: { value: "newbie" } });
  fireEvent.input(screen.getByTestId("register-password"), { target: { value: "longenough1" } });
  fireEvent.input(screen.getByTestId("register-password-confirm"), {
    target: { value: "longenough1" },
  });
  fireEvent.click(screen.getByTestId("register-submit"));
}

describe("Register", () => {
  it("register shows the bind step instead of signing in", async () => {
    await registerAs("?returnUrl=" + encodeURIComponent("/invite/AbCd1234"));
    await waitFor(() =>
      expect(screen.getByTestId("landed").textContent).toBe(
        "/register/bind?returnUrl=" + encodeURIComponent("/invite/AbCd1234"),
      ),
    );
  });

  it("register ignores an external returnUrl", async () => {
    await registerAs("?returnUrl=" + encodeURIComponent("//evil.example/x"));
    await waitFor(() => expect(screen.getByTestId("landed").textContent).toBe("/register/bind"));
  });

  it("shows no form when only invited people may register: the server takes no registration", async () => {
    mocks.settings.mockResolvedValue({
      oidc_enabled: false,
      oidc_providers: [],
      auth_methods: { local: true },
      registration_policy: "invite_only",
    });
    window.history.pushState({}, "", "/register");
    render(() => (
      <Router>
        <Route path="/register" component={Register} />
      </Router>
    ));
    await waitFor(() => expect(screen.queryByTestId("register-username")).toBeNull());
    expect(screen.queryByTestId("register-submit")).toBeNull();
  });

  it("register_shows_setup_code_on_fresh_server: the form with the code field, also when closed", async () => {
    mocks.settings.mockResolvedValue({
      oidc_enabled: true,
      oidc_providers: [{ slug: "sso", display_name: "SSO", icon_hint: null }],
      auth_methods: { local: true },
      registration_policy: "closed",
      setup_code_required: true,
    });
    mocks.register.mockResolvedValue({ user_id: "u1", username: "erster", ticket_expires_at: "t" });
    window.history.pushState({}, "", "/register");
    render(() => (
      <Router>
        <Route path="/register" component={Register} />
        <Route path="*" component={Landing} />
      </Router>
    ));
    const code = await screen.findByTestId("register-setup-code");
    expect(screen.getByText("Server setup code")).toBeTruthy();
    // The command is plain text, without Markdown backticks.
    expect(screen.getByText(/kaiku-admin setup-code/).textContent).not.toContain("`");
    expect(screen.queryByText("Registration is closed")).toBeNull();
    fireEvent.input(code, { target: { value: " abcd-efgh-ijkl-mnop-qrst " } });
    fireEvent.input(screen.getByTestId("register-username"), { target: { value: "erster" } });
    fireEvent.input(screen.getByTestId("register-password"), { target: { value: "longenough1" } });
    fireEvent.input(screen.getByTestId("register-password-confirm"), {
      target: { value: "longenough1" },
    });
    fireEvent.click(screen.getByTestId("register-submit"));
    await waitFor(() => expect(mocks.register).toHaveBeenCalled());
    expect(mocks.register.mock.calls[0][5]).toBe("abcd-efgh-ijkl-mnop-qrst");
  });

  it("a closed server with accounts shows the closed notice and no form, as before", async () => {
    mocks.settings.mockResolvedValue({
      oidc_enabled: false,
      oidc_providers: [],
      auth_methods: { local: true },
      registration_policy: "closed",
      setup_code_required: false,
    });
    window.history.pushState({}, "", "/register");
    render(() => (
      <Router>
        <Route path="/register" component={Register} />
      </Router>
    ));
    expect(await screen.findByText("Registration is closed")).toBeTruthy();
    expect(screen.queryByTestId("register-username")).toBeNull();
    expect(screen.queryByTestId("register-setup-code")).toBeNull();
  });

  it("offers no sign-up through a provider: it creates no account", async () => {
    mocks.settings.mockResolvedValue({
      oidc_enabled: true,
      oidc_providers: [{ slug: "sso", display_name: "My IdP", icon_hint: null }],
      auth_methods: { local: true },
      registration_policy: "open",
      setup_code_required: false,
    });
    window.history.pushState({}, "", "/register");
    render(() => (
      <Router>
        <Route path="/register" component={Register} />
      </Router>
    ));
    expect(await screen.findByTestId("register-username")).toBeTruthy();
    await waitFor(() => expect(mocks.settings).toHaveBeenCalled());
    expect(screen.queryByText(/My IdP/)).toBeNull();
  });

  it("local accounts switched off on a server with accounts: the closed notice and no form", async () => {
    mocks.settings.mockResolvedValue({
      oidc_enabled: true,
      oidc_providers: [{ slug: "sso", display_name: "My IdP", icon_hint: null }],
      auth_methods: { local: false },
      registration_policy: "open",
      setup_code_required: false,
    });
    window.history.pushState({}, "", "/register");
    render(() => (
      <Router>
        <Route path="/register" component={Register} />
      </Router>
    ));
    expect(await screen.findByText("Registration is closed")).toBeTruthy();
    expect(screen.queryByTestId("register-username")).toBeNull();
  });

  it("an open server with accounts (or an older server) asks for no setup code", async () => {
    await registerAs("");
    await waitFor(() => expect(mocks.register).toHaveBeenCalled());
    expect(screen.queryByTestId("register-setup-code")).toBeNull();
    expect(mocks.register.mock.calls[0][5]).toBeUndefined();
  });

  it("talks to the server the sign-in page chose (the desktop override) for the settings and the registration", async () => {
    // What the sign-in page does with the native override.
    setSignInServer("https://own.server.test/");
    await registerAs("");
    await waitFor(() => expect(mocks.register).toHaveBeenCalled());
    expect(mocks.settings).toHaveBeenCalledWith("https://own.server.test");
    expect(mocks.settings).not.toHaveBeenCalledWith(window.location.origin);
    expect(mocks.register.mock.calls[0][0]).toBe("https://own.server.test");
  });

  it("without a choice of the sign-in page, settings and registration go to the default server as before", async () => {
    await registerAs("");
    await waitFor(() => expect(mocks.register).toHaveBeenCalled());
    expect(mocks.settings).toHaveBeenCalledWith(window.location.origin);
    expect(mocks.register.mock.calls[0][0]).toBe(window.location.origin);
  });

  it("a fresh server with local accounts switched off still shows the form with the code field", async () => {
    mocks.settings.mockResolvedValue({
      oidc_enabled: false,
      oidc_providers: [],
      auth_methods: { local: false },
      registration_policy: "closed",
      setup_code_required: true,
    });
    window.history.pushState({}, "", "/register");
    render(() => (
      <Router>
        <Route path="/register" component={Register} />
      </Router>
    ));
    expect(await screen.findByTestId("register-setup-code")).toBeTruthy();
    expect(screen.getByTestId("register-username")).toBeTruthy();
  });
});

describe("Register: the server before a sign-in (browser)", () => {
  afterEach(() => {
    vi.unstubAllEnvs();
    vi.restoreAllMocks();
  });

  it("with a build default and nothing remembered, settings and registration go to the build default", async () => {
    vi.stubEnv("VITE_SERVER_URL", "https://default.example");
    await registerAs("");
    await waitFor(() => expect(mocks.register).toHaveBeenCalled());
    expect(mocks.settings).toHaveBeenCalledWith("https://default.example");
    expect(mocks.settings).not.toHaveBeenCalledWith(window.location.origin);
    expect(mocks.register.mock.calls[0][0]).toBe("https://default.example");
  });
});

describe("Register: the server asks for the setup code", () => {
  it("after a refusal for the code the field is there, also when the settings could not be read", async () => {
    mocks.settings.mockRejectedValue(new Error("offline"));
    // What the auth store throws for the server's refusal.
    mocks.register.mockRejectedValueOnce(
      new Error("refused", {
        cause: new HttpError(403, "The first account needs the server setup code", "SETUP_CODE_REQUIRED"),
      }),
    );
    mocks.register.mockResolvedValueOnce({ user_id: "u1", username: "erster", ticket_expires_at: "t" });
    window.history.pushState({}, "", "/register");
    render(() => (
      <Router>
        <Route path="/register" component={Register} />
        <Route path="*" component={Landing} />
      </Router>
    ));
    fireEvent.input(await screen.findByTestId("register-username"), { target: { value: "erster" } });
    fireEvent.input(screen.getByTestId("register-password"), { target: { value: "longenough1" } });
    fireEvent.input(screen.getByTestId("register-password-confirm"), {
      target: { value: "longenough1" },
    });
    expect(screen.queryByTestId("register-setup-code")).toBeNull();
    fireEvent.click(screen.getByTestId("register-submit"));
    await waitFor(() => expect(mocks.register).toHaveBeenCalledTimes(1));
    expect(mocks.register.mock.calls[0][5]).toBeUndefined();
    const code = await screen.findByTestId("register-setup-code");
    const needed = /first account of this server needs the server setup code/;
    expect(await screen.findByText(needed)).toBeTruthy();
    // An empty field is asked for here, not sent.
    fireEvent.click(screen.getByTestId("register-submit"));
    expect(await screen.findByText(needed)).toBeTruthy();
    expect(mocks.register).toHaveBeenCalledTimes(1);
    fireEvent.input(code, { target: { value: "ABCD-EFGH-JKLM-NPQR-STUV" } });
    fireEvent.click(screen.getByTestId("register-submit"));
    await waitFor(() => expect(mocks.register).toHaveBeenCalledTimes(2));
    expect(mocks.register.mock.calls[1][5]).toBe("ABCD-EFGH-JKLM-NPQR-STUV");
  });
});
