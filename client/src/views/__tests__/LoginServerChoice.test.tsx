// Desktop: the app knows no server by itself. It asks for one, takes it only
// after a Kaiku server answered there, and offers it again at the next start.
import { describe, it, expect, vi, afterEach, beforeEach } from "vitest";
import { render, screen, fireEvent, cleanup, waitFor } from "@solidjs/testing-library";
import { Router, Route } from "@solidjs/router";

const tauriMode = vi.hoisted(() => ({ on: true }));
const api = vi.hoisted(() => ({
  fetchServerSettings: vi.fn(),
  getDefaultServerUrl: vi.fn(),
  passwordLogin: vi.fn(),
  pendingRegistration: vi.fn(),
}));

vi.mock("@/lib/tauri/registration", () => ({ pendingRegistration: api.pendingRegistration }));
vi.mock("@/lib/tauri", () => ({
  fetchServerSettings: api.fetchServerSettings,
  getDefaultServerUrl: api.getDefaultServerUrl,
  passwordLogin: api.passwordLogin,
  oidcAuthorize: vi.fn(),
  createQrAttempt: vi.fn(),
  pollAttempt: vi.fn(() => new Promise(() => {})),
  cancelAttempt: vi.fn().mockResolvedValue(undefined),
  collectAttempt: vi.fn(),
  attemptTotp: vi.fn(),
}));
vi.mock("@/lib/tauri/common", async () => {
  const actual = await vi.importActual<typeof import("@/lib/tauri/common")>("@/lib/tauri/common");
  return { ...actual, isTauri: () => tauriMode.on };
});

import Login from "../Login";
// Loaded up front: the page loads it on demand, which can be slow in a test.
import "@/components/auth/login/ServerChoice";
import { forgetSignInServer, signInServer } from "@/lib/signInServer";
import { leaveFlow } from "@/stores/loginFlow";
import { setAuthState } from "@/stores/auth";

const LAST = "kaiku:last-server";
const SETTINGS = {
  oidc_enabled: false,
  oidc_providers: [],
  auth_methods: { local: true },
  registration_policy: "closed",
};

function renderLogin() {
  render(() => (
    <Router>
      <Route path="/" component={Login} />
    </Router>
  ));
}

async function enter(address: string) {
  fireEvent.input(await screen.findByLabelText("Server address"), { target: { value: address } });
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
}

beforeEach(() => {
  tauriMode.on = true;
  vi.stubEnv("VITE_SERVER_URL", "");
  localStorage.removeItem(LAST);
  api.getDefaultServerUrl.mockResolvedValue(null);
  api.pendingRegistration.mockResolvedValue(null);
  api.fetchServerSettings.mockResolvedValue(SETTINGS);
});

afterEach(async () => {
  cleanup();
  await leaveFlow();
  forgetSignInServer();
  localStorage.removeItem(LAST);
  setAuthState({ error: null, isLoading: false });
  vi.unstubAllEnvs();
  vi.clearAllMocks();
});

describe("the desktop app's server", () => {
  it("leads back to a registration that a restart interrupted", async () => {
    localStorage.setItem(LAST, "https://chat.example.com");
    api.pendingRegistration.mockResolvedValue("https://chat.example.com");
    renderLogin();
    expect(await screen.findByText(/Your registration on chat\.example\.com isn't finished/)).toBeTruthy();
    expect(screen.getByRole("link", { name: "Continue" }).getAttribute("href")).toBe("/register/bind");
  });

  it("asks for the address first and signs in only there", async () => {
    renderLogin();
    await screen.findByLabelText("Server address");
    expect(screen.queryByPlaceholderText("Enter your username")).toBeNull();
    expect(api.fetchServerSettings).not.toHaveBeenCalled();

    await enter("Chat.Example.com/");
    fireEvent.input(await screen.findByPlaceholderText("Enter your username"), { target: { value: "alice" } });
    expect(screen.getByText("Server: chat.example.com")).toBeTruthy();
    expect(signInServer()).toBe("https://chat.example.com");
    expect(localStorage.getItem(LAST)).toBe("https://chat.example.com");

    api.passwordLogin.mockReturnValue(new Promise(() => {}));
    fireEvent.click(screen.getByTestId("login-show-password"));
    fireEvent.input(screen.getByPlaceholderText("Enter your password"), { target: { value: "pw" } });
    fireEvent.click(screen.getByTestId("login-submit"));
    await waitFor(() => expect(api.passwordLogin).toHaveBeenCalled());
    expect(api.passwordLogin.mock.calls[0][0]).toBe("https://chat.example.com");
  });

  it("starts with the server used last", async () => {
    localStorage.setItem(LAST, "https://chat.example.com");
    renderLogin();
    await screen.findByPlaceholderText("Enter your username");
    expect(screen.getByText("Server: chat.example.com")).toBeTruthy();
  });

  it("does not take an address where no Kaiku server answers", async () => {
    renderLogin();
    api.fetchServerSettings.mockRejectedValueOnce(new TypeError("Failed to fetch"));
    await enter("nobody.example.com");
    expect((await screen.findByRole("alert")).textContent).toMatch(/No Kaiku server answered/);
    // Another web server that answers with some JSON.
    api.fetchServerSettings.mockResolvedValueOnce({ hello: "world" });
    await enter("other.example.com");
    await waitFor(() => expect(api.fetchServerSettings).toHaveBeenCalledTimes(2));
    expect((await screen.findByRole("alert")).textContent).toMatch(/No Kaiku server answered/);
    expect(localStorage.getItem(LAST)).toBeNull();
    expect(signInServer()).toBe("");
  });

  it("refuses an unencrypted address without asking it anything", async () => {
    renderLogin();
    await enter("http://chat.example.com");
    expect((await screen.findByRole("alert")).textContent).toMatch(/https/);
    expect(api.fetchServerSettings).not.toHaveBeenCalled();
  });

  it("changes the server, and Cancel keeps the old one", async () => {
    localStorage.setItem(LAST, "https://one.example.com");
    renderLogin();
    fireEvent.click(await screen.findByTestId("login-change-server"));
    await screen.findByLabelText("Server address");
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await screen.findByText("Server: one.example.com");

    fireEvent.click(screen.getByTestId("login-change-server"));
    await enter("two.example.com");
    await screen.findByText("Server: two.example.com");
    expect(signInServer()).toBe("https://two.example.com");
  });

  it("does not carry a typed password over to another server", async () => {
    localStorage.setItem(LAST, "https://one.example.com");
    renderLogin();
    fireEvent.input(await screen.findByPlaceholderText("Enter your username"), { target: { value: "alice" } });
    fireEvent.click(screen.getByTestId("login-show-password"));
    fireEvent.input(screen.getByPlaceholderText("Enter your password"), { target: { value: "for-one" } });

    // Looking and going back keeps what was typed.
    fireEvent.click(screen.getByTestId("login-change-server"));
    fireEvent.click(await screen.findByRole("button", { name: "Cancel" }));
    expect((screen.getByPlaceholderText("Enter your password") as HTMLInputElement).value).toBe("for-one");

    fireEvent.click(screen.getByTestId("login-change-server"));
    await enter("two.example.com");
    await screen.findByText("Server: two.example.com");
    expect((screen.getByPlaceholderText("Enter your username") as HTMLInputElement).value).toBe("");
    fireEvent.click(screen.getByTestId("login-show-password"));
    expect((screen.getByPlaceholderText("Enter your password") as HTMLInputElement).value).toBe("");
  });

  it("shows no form before the app has said which server it uses", async () => {
    localStorage.setItem(LAST, "https://one.example.com");
    let answer: (url: string | null) => void = () => {};
    api.getDefaultServerUrl.mockReturnValue(new Promise((r) => { answer = r; }));
    renderLogin();
    expect(screen.queryByPlaceholderText("Enter your username")).toBeNull();
    answer("https://two.example.com");
    await screen.findByText("Server: two.example.com");
    expect(screen.getByPlaceholderText("Enter your username")).toBeTruthy();
  });

  it("the browser keeps its own server and never asks", async () => {
    tauriMode.on = false;
    localStorage.setItem(LAST, "https://elsewhere.example.com");
    renderLogin();
    await screen.findByPlaceholderText("Enter your username");
    expect(screen.queryByTestId("login-change-server")).toBeNull();
    expect(signInServer()).toBe(window.location.origin);
  });
});
