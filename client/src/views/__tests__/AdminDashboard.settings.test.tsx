/**
 * The real settings panel inside the real dashboard: it loads once admin mode
 * is on, shows no values before that, and a later status refresh leaves the
 * open panel and its dialogs alone.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, cleanup, waitFor } from "@solidjs/testing-library";

const api = vi.hoisted(() => ({
  checkAdminStatus: vi.fn(),
  getAdminStats: vi.fn(),
  adminDeElevate: vi.fn(),
  adminElevateWithStepUp: vi.fn(),
  adminGetAuthSettings: vi.fn(),
  adminUpdateAuthSettings: vi.fn(),
  adminListOidcProviders: vi.fn(),
  adminCreateOidcProvider: vi.fn(),
  adminUpdateOidcProvider: vi.fn(),
  adminDeleteOidcProvider: vi.fn(),
}));
vi.mock("@/lib/tauri", async () => {
  const common = await vi.importActual<typeof import("@/lib/tauri/common")>("@/lib/tauri/common");
  return { HttpError: common.HttpError, ...api };
});
const navigate = vi.hoisted(() => vi.fn());
vi.mock("@solidjs/router", () => ({ useNavigate: () => navigate }));
vi.mock("@/components/admin/ElevateDialog", () => ({ default: () => <div data-testid="elevate-dialog" /> }));
vi.mock("@/components/admin", async () => {
  const sidebar = await vi.importActual<typeof import("@/components/admin/AdminSidebar")>("@/components/admin/AdminSidebar");
  const settings = await vi.importActual<typeof import("@/components/admin/AdminSettings")>("@/components/admin/AdminSettings");
  const stub = () => null;
  return {
    AdminSidebar: sidebar.default,
    AdminSettings: settings.default,
    UsersPanel: stub,
    GuildsPanel: stub,
    AuditLogPanel: stub,
    ReportsPanel: stub,
    CommandCenterPanel: stub,
    PlatformPagesPanel: stub,
  };
});

import AdminDashboard from "../AdminDashboard";
import { checkAdminStatus, elevateWithStepUp, markElevationEnded, resetAdminState } from "@/stores/admin";
import { HttpError } from "@/lib/tauri/common";

/** An answer that takes a moment, like the network. */
const later = <T,>(value: T) => () => new Promise<T>((resolve) => setTimeout(() => resolve(value), 1));
const settle = () => new Promise((resolve) => setTimeout(resolve, 60));
const inTenMinutes = () => new Date(Date.now() + 600_000).toISOString();
const status = (is_admin: boolean, is_elevated: boolean) =>
  later({ is_admin, is_elevated, elevation_expires_at: is_elevated ? inTenMinutes() : null });
const closedServer = { auth_methods: { local: true, oidc: true }, registration_policy: "closed" };

const openSettings = async () => {
  render(() => <AdminDashboard />);
  fireEvent.click(await screen.findByTestId("admin-tab-settings"));
};
const policy = (name: RegExp) => screen.findByRole("button", { name });
const formShown = () => screen.queryByRole("button", { name: /^Open/ }) !== null;

beforeEach(() => {
  resetAdminState();
  for (const f of Object.values(api)) f.mockReset();
  navigate.mockReset();
  api.checkAdminStatus.mockImplementation(status(true, false));
  api.getAdminStats.mockResolvedValue({ user_count: 3, guild_count: 1, banned_count: 0 });
  api.adminElevateWithStepUp.mockImplementation(later({ elevated: true, expires_at: inTenMinutes(), session_id: "s" }));
  api.adminGetAuthSettings.mockImplementation(later(closedServer));
  api.adminListOidcProviders.mockImplementation(later([]));
});
afterEach(cleanup);

describe("Admin settings without admin mode", () => {
  it("asks for the status once and does not ask for the settings", async () => {
    await openSettings();
    await settle();
    expect(api.checkAdminStatus).toHaveBeenCalledTimes(1);
    expect(api.adminGetAuthSettings).not.toHaveBeenCalled();
  });

  it("shows the admin mode hint and no form", async () => {
    await openSettings();
    await settle();
    expect(document.body.textContent).toContain("Turn on admin mode to see and change these settings");
    expect(formShown()).toBe(false);
    expect(screen.queryByRole("switch")).toBeNull();
  });

  it("keeps the dialog opened from the panel when the status is read again", async () => {
    await openSettings();
    fireEvent.click(await screen.findByRole("button", { name: "Turn on admin mode" }));
    expect(screen.getByTestId("elevate-dialog")).toBeTruthy();
    await checkAdminStatus();
    await settle();
    expect(screen.getByTestId("elevate-dialog")).toBeTruthy();
  });

  it("loads the real values once admin mode is turned on", async () => {
    await openSettings();
    await settle();
    await elevateWithStepUp();
    expect((await policy(/^Closed/)).getAttribute("aria-pressed")).toBe("true");
    expect((await policy(/^Open/)).getAttribute("aria-pressed")).toBe("false");
    expect(api.adminGetAuthSettings).toHaveBeenCalledTimes(1);
  });
});

describe("Admin settings with admin mode", () => {
  beforeEach(() => api.checkAdminStatus.mockImplementation(status(true, true)));

  it("takes the form away when admin mode ends and loads again when it returns", async () => {
    await openSettings();
    await policy(/^Closed/);
    markElevationEnded();
    expect(formShown()).toBe(false);
    expect(document.body.textContent).toContain("Turn on admin mode to see and change these settings");

    api.adminGetAuthSettings.mockImplementation(later({ ...closedServer, registration_policy: "open" }));
    await elevateWithStepUp();
    expect((await policy(/^Open/)).getAttribute("aria-pressed")).toBe("true");
    expect(api.adminGetAuthSettings).toHaveBeenCalledTimes(2);
  });

  it("shows a stored invite-only policy as closed and does not offer it", async () => {
    api.adminGetAuthSettings.mockImplementation(later({ ...closedServer, registration_policy: "invite_only" }));
    await openSettings();
    expect((await policy(/^Closed/)).getAttribute("aria-pressed")).toBe("true");
    expect(screen.queryByRole("button", { name: /invite only/i })).toBeNull();
  });

  it("drops the answer to a load from before admin mode ended", async () => {
    let answerFirst!: (value: typeof closedServer) => void;
    api.adminGetAuthSettings.mockImplementationOnce(() => new Promise((resolve) => { answerFirst = resolve; }));
    await openSettings();
    await waitFor(() => expect(api.adminGetAuthSettings).toHaveBeenCalledTimes(1));
    markElevationEnded();
    api.adminGetAuthSettings.mockImplementation(later({ ...closedServer, registration_policy: "open" }));
    await elevateWithStepUp();
    expect((await policy(/^Open/)).getAttribute("aria-pressed")).toBe("true");
    answerFirst(closedServer);
    await settle();
    expect((await policy(/^Open/)).getAttribute("aria-pressed")).toBe("true");
  });

  it("offers a retry instead of a form when loading fails", async () => {
    api.adminGetAuthSettings.mockRejectedValueOnce(new HttpError(500, "raw", "INTERNAL_ERROR"));
    await openSettings();
    const retry = await screen.findByRole("button", { name: "Try again" });
    expect(formShown()).toBe(false);
    fireEvent.click(retry);
    expect((await policy(/^Closed/)).getAttribute("aria-pressed")).toBe("true");
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
  });

  it("shows the hint, not a retry, when the server says admin mode is over", async () => {
    api.adminGetAuthSettings.mockRejectedValue(new HttpError(403, "raw", "ELEVATION_REQUIRED"));
    await openSettings();
    await waitFor(() => expect(document.body.textContent).toContain("Turn on admin mode to see and change"));
    await settle();
    expect(screen.queryByRole("button", { name: "Try again" })).toBeNull();
    expect(formShown()).toBe(false);
    expect(api.adminGetAuthSettings).toHaveBeenCalledTimes(1);
  });

  it("can be used again after a provider was added", async () => {
    api.adminCreateOidcProvider.mockResolvedValue({});
    await openSettings();
    fireEvent.click(await screen.findByRole("button", { name: /Add Provider/ }));
    fireEvent.click(screen.getByRole("button", { name: /GitHub/ }));
    fireEvent.input(screen.getByPlaceholderText("OAuth client ID"), { target: { value: "id" } });
    fireEvent.input(screen.getByPlaceholderText("OAuth client secret"), { target: { value: "secret" } });
    fireEvent.click(screen.getByRole("button", { name: "Create" }));
    await waitFor(() => expect(document.body.textContent).toContain("Provider created"));
    expect((await policy(/^Open/)).hasAttribute("disabled")).toBe(false);
  });

  it("does not load again when admin mode ended while a provider was saved", async () => {
    let saved!: (value: object) => void;
    api.adminCreateOidcProvider.mockImplementation(() => new Promise((resolve) => { saved = resolve; }));
    await openSettings();
    fireEvent.click(await screen.findByRole("button", { name: /Add Provider/ }));
    fireEvent.click(screen.getByRole("button", { name: /GitHub/ }));
    fireEvent.input(screen.getByPlaceholderText("OAuth client ID"), { target: { value: "id" } });
    fireEvent.input(screen.getByPlaceholderText("OAuth client secret"), { target: { value: "secret" } });
    fireEvent.click(screen.getByRole("button", { name: "Create" }));
    await waitFor(() => expect(api.adminCreateOidcProvider).toHaveBeenCalled());
    markElevationEnded();
    saved({});
    await settle();
    expect(api.adminGetAuthSettings).toHaveBeenCalledTimes(1);
    expect(formShown()).toBe(false);
  });

  it("sends a person away who is no longer an admin", async () => {
    await openSettings();
    await policy(/^Closed/);
    expect(navigate).not.toHaveBeenCalled();
    api.checkAdminStatus.mockImplementation(status(false, false));
    await checkAdminStatus();
    await waitFor(() => expect(navigate).toHaveBeenCalledWith("/", { replace: true }));
    expect(formShown()).toBe(false);
  });
});
