import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, cleanup, waitFor, within } from "@solidjs/testing-library";

const api = vi.hoisted(() => ({ mfaDisable: vi.fn() }));
vi.mock("@/lib/tauri", async (orig) => ({ ...(await orig<object>()), ...api }));
const stepUp = vi.hoisted(() => vi.fn(async (_req: unknown, run: () => Promise<unknown>) => run()));
vi.mock("@/lib/stepUp", async (orig) => ({ ...(await orig<object>()), withStepUp: stepUp }));
vi.mock("@/components/ui/Toast", () => ({ showToast: vi.fn() }));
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
  });
});
