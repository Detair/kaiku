import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, cleanup, waitFor, within } from "@solidjs/testing-library";

const api = vi.hoisted(() => ({ mfaDisable: vi.fn(), mfaSetup: vi.fn(), mfaVerify: vi.fn() }));
vi.mock("@/lib/tauri", async (orig) => ({ ...(await orig<object>()), ...api }));
const stepUp = vi.hoisted(() => vi.fn(async (_req: unknown, run: () => Promise<unknown>) => run()));
vi.mock("@/lib/stepUp", async (orig) => ({ ...(await orig<object>()), withStepUp: stepUp }));
vi.mock("@/components/ui/Toast", () => ({ showToast: vi.fn() }));
vi.mock("qrcode", () => ({ default: { toDataURL: vi.fn(async () => "data:image/png;base64,AAAA") } }));
const empty = vi.hoisted(() => () => ({ default: () => null }));
vi.mock("../PasskeysSection", empty);
vi.mock("../PasskeyBrowserSetting", empty);
vi.mock("../security/SecurityOverview", empty);
vi.mock("../security/KeyDevicesSection", empty);
vi.mock("../security/PasswordSection", empty);
vi.mock("../security/RecoveryCodesSection", empty);
vi.mock("../security/RecoveryContactSection", empty);
vi.mock("../security/SecurityLogSection", empty);

import SecuritySettings from "../SecuritySettings";
import { authState, setAuthState } from "@/stores/auth";
import { closeSignOutOthers, signOutOthersPrompt } from "@/stores/security";
import { signInAs } from "../security/__tests__/securityTestUtils";

beforeEach(() => {
  api.mfaDisable.mockReset().mockResolvedValue(undefined);
  signInAs("full", { mfa_enabled: true });
});
afterEach(() => {
  cleanup();
  setAuthState({ user: null });
});

describe("SecuritySettings, authenticator app", () => {
  it("removing it asks for the confirmation step, not for a code", async () => {
    render(() => <SecuritySettings onViewRecoveryKey={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Remove authenticator app" }));
    const dialog = within(screen.getByRole("dialog"));
    expect(dialog.queryByRole("textbox")).toBeNull();

    fireEvent.click(dialog.getByRole("button", { name: "Remove authenticator app" }));

    await waitFor(() => expect(authState.user?.mfa_enabled).toBe(false));
    expect(stepUp.mock.calls[0][0]).toMatchObject({ action: "totp.remove" });
    expect(api.mfaDisable).toHaveBeenCalledWith();
    expect(screen.queryByRole("dialog")).toBeNull();
    closeSignOutOthers();
  });

  it("a set-up whose last step is left with Escape counts", async () => {
    signInAs("full", { mfa_enabled: false });
    api.mfaSetup.mockResolvedValue({ secret: "S", qr_code_url: "otpauth://totp/x" });
    api.mfaVerify.mockResolvedValue({ success: true, message: "ok" });
    render(() => <SecuritySettings onViewRecoveryKey={vi.fn()} />);
    fireEvent.click(screen.getByRole("button", { name: "Set up authenticator app" }));
    const next = (await screen.findByRole("button", { name: "Next" })) as HTMLButtonElement;
    await waitFor(() => expect(next.disabled).toBe(false));
    fireEvent.click(next);
    fireEvent.input(screen.getByLabelText("Code"), { target: { value: "123456" } });
    fireEvent.click(screen.getByRole("button", { name: "Check and turn on" }));
    await screen.findByText("Your authenticator app is set up");

    expect(authState.user?.mfa_enabled).toBe(true);
    expect(signOutOthersPrompt()).toBe(false);
    fireEvent.keyDown(document.activeElement ?? document.body, { key: "Escape" });

    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(signOutOthersPrompt()).toBe(true);
    closeSignOutOthers();
  });
});
