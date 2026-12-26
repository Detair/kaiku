import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, fireEvent, waitFor, cleanup } from "@solidjs/testing-library";

const api = vi.hoisted(() => ({
  canUsePasskeys: vi.fn(() => true),
  listPasskeys: vi.fn(),
  stepUpWithPasskey: vi.fn(),
  registerPasskey: vi.fn(),
  renamePasskey: vi.fn(),
  deletePasskey: vi.fn(),
}));
const signalRemoved = vi.hoisted(() => vi.fn());
const tauriMode = vi.hoisted(() => ({ on: false }));

vi.mock("@/lib/tauri/passkeys", async () => ({
  ...(await vi.importActual<object>("@/lib/tauri/passkeys")),
  ...api,
}));
vi.mock("@/lib/webauthn", async () => ({
  ...(await vi.importActual<object>("@/lib/webauthn")),
  signalRemoved,
}));
const stepUp = vi.hoisted(() => vi.fn(async (_req: unknown, run: () => Promise<unknown>) => run()));
vi.mock("@/lib/stepUp", async (orig) => ({ ...(await orig<object>()), withStepUp: stepUp }));
vi.mock("@/lib/tauri/common", async () => ({
  ...(await vi.importActual<object>("@/lib/tauri/common")),
  isTauri: () => tauriMode.on,
}));

import PasskeysSection from "../PasskeysSection";
import { HttpError } from "@/lib/tauri/common";
import { PasskeyError } from "@/lib/tauri/passkeys";
import { StepUpCancelled } from "@/lib/stepUp";

const ACTIVE = {
  id: "p-1",
  label: "Laptop",
  state: "active",
  created_at: "2026-11-01T10:00:00Z",
  last_used_at: "2026-11-02T10:00:00Z",
  ready_at: null,
  backup_eligible: true,
  backup_state: true,
  transports: [],
  aaguid: null,
};
const PENDING = { ...ACTIVE, id: "p-2", label: "Phone", state: "pending", ready_at: "2026-11-05T10:00:00Z", backup_state: false, last_used_at: null };
const REMOVED = { rp_id: "chat.example.com", user_handle: "dQ", credential_id: "Yw", remaining_credential_ids: [] };

function list(...passkeys: unknown[]) {
  api.listPasskeys.mockResolvedValue({ rp_id: "chat.example.com", user_handle: "dQ", passkeys });
}

beforeEach(() => {
  tauriMode.on = false;
  for (const f of Object.values(api)) f.mockReset();
  api.canUsePasskeys.mockReturnValue(true);
  signalRemoved.mockReset();
  stepUp.mockClear();
  api.stepUpWithPasskey.mockResolvedValue({ action: "passkey.add", target: "", via: "passkey", expires_at: "x" });
});
afterEach(cleanup);

describe("PasskeysSection", () => {
  it("lists passkeys with synced badge and last use", async () => {
    list(ACTIVE);
    render(() => <PasskeysSection />);
    expect(await screen.findByText("Laptop")).toBeTruthy();
    expect(screen.getByText("Synced")).toBeTruthy();
    expect(screen.getByText(/Last used/)).toBeTruthy();
  });

  it("pending passkey shows ready time without actions", async () => {
    list(ACTIVE, PENDING);
    render(() => <PasskeysSection />);
    expect(await screen.findByText(/Ready at/)).toBeTruthy();
    const row = screen.getByText("Phone").closest("li")!;
    expect(row.querySelectorAll("button").length).toBe(0);
  });

  it("add steps up for passkey.add, then registers", async () => {
    list(ACTIVE);
    api.registerPasskey.mockResolvedValue({ ...ACTIVE, id: "p-3", label: "New" });
    render(() => <PasskeysSection />);
    fireEvent.click(await screen.findByRole("button", { name: "Add a passkey" }));
    await waitFor(() => expect(api.registerPasskey).toHaveBeenCalledOnce());
    expect(stepUp.mock.calls[0][0]).toMatchObject({ action: "passkey.add", target: "" });
    expect(api.stepUpWithPasskey).not.toHaveBeenCalled();
  });

  // PR #748 review: a PC session steps up only with a passkey (a device grant
  // covers the key phone's own session), so without one "Add" is a dead end.
  // The first passkey comes from the key phone's setup link instead.
  it("without a passkey step-up there is no add button, only the setup-link path", async () => {
    list();
    render(() => <PasskeysSection />);
    expect(await screen.findByText("No passkeys yet.")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Add a passkey" })).toBeNull();
    expect(screen.getByText(/open “Add a phone” in the Kaiku app on your key phone/)).toBeTruthy();
    cleanup();
    // A pending passkey cannot step up either.
    list(PENDING);
    render(() => <PasskeysSection />);
    expect(await screen.findByText("Phone")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Add a passkey" })).toBeNull();
    expect(screen.getByText(/open “Add a phone” in the Kaiku app on your key phone/)).toBeTruthy();
    cleanup();
    // A browser without passkeys cannot run the step-up ceremony.
    api.canUsePasskeys.mockReturnValue(false);
    list(ACTIVE);
    render(() => <PasskeysSection />);
    expect(await screen.findByText("Laptop")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Add a passkey" })).toBeNull();
  });

  it("a cancelled step-up adds nothing and says nothing", async () => {
    list(ACTIVE);
    stepUp.mockRejectedValueOnce(new StepUpCancelled());
    render(() => <PasskeysSection />);
    fireEvent.click(await screen.findByRole("button", { name: "Add a passkey" }));
    await waitFor(() => expect(stepUp).toHaveBeenCalled());
    expect(api.registerPasskey).not.toHaveBeenCalled();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("remove steps up for that passkey, deletes and signals", async () => {
    list(ACTIVE, { ...ACTIVE, id: "p-9", label: "Other" });
    api.deletePasskey.mockResolvedValue(REMOVED);
    render(() => <PasskeysSection />);
    fireEvent.click((await screen.findAllByRole("button", { name: "Remove" }))[0]);
    // Removing the passkey this session came from ends the session: said up front.
    expect(screen.getByText(/If you signed in here with it, you will be signed out\./)).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Remove passkey" }));
    await waitFor(() => expect(signalRemoved).toHaveBeenCalledWith(REMOVED));
    expect(api.stepUpWithPasskey).toHaveBeenCalledWith("passkey.remove", "p-1", expect.any(AbortSignal));
    expect(api.deletePasskey).toHaveBeenCalledWith("p-1");
  });

  it("last passkey removal shows the add-another-first message", async () => {
    list(ACTIVE);
    api.deletePasskey.mockRejectedValue(new HttpError(409, "x", "LAST_STRONG_AUTHENTICATOR"));
    render(() => <PasskeysSection />);
    fireEvent.click(await screen.findByRole("button", { name: "Remove" }));
    fireEvent.click(screen.getByRole("button", { name: "Remove passkey" }));
    expect(await screen.findByText("This is your only phone or passkey. Add another one first.")).toBeTruthy();
    expect(signalRemoved).not.toHaveBeenCalled();
  });

  it("a passkey that is too new to remove an older one says why", async () => {
    list(ACTIVE);
    api.deletePasskey.mockRejectedValue(
      new HttpError(403, "x", "AUTHENTICATOR_TOO_NEW", { allowed_at: "2026-12-27T09:30:00Z" }),
    );
    render(() => <PasskeysSection />);
    fireEvent.click(await screen.findByRole("button", { name: "Remove" }));
    fireEvent.click(screen.getByRole("button", { name: "Remove passkey" }));
    expect(await screen.findByText(/added too recently to change your older sign-in methods/)).toBeTruthy();
  });

  it("rename validates length", async () => {
    list(ACTIVE);
    api.renamePasskey.mockResolvedValue({ ...ACTIVE, label: "Work" });
    render(() => <PasskeysSection />);
    fireEvent.click(await screen.findByRole("button", { name: "Rename" }));
    const input = screen.getByLabelText("Passkey name");
    fireEvent.input(input, { target: { value: "x".repeat(65) } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    expect(await screen.findByText("The name must be 1 to 64 characters.")).toBeTruthy();
    expect(api.renamePasskey).not.toHaveBeenCalled();
    fireEvent.input(input, { target: { value: "Work" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => expect(api.renamePasskey).toHaveBeenCalledWith("p-1", "Work"));
  });

  it("desktop shows no add button and the browser notice", async () => {
    tauriMode.on = true;
    list(ACTIVE);
    render(() => <PasskeysSection />);
    expect(await screen.findByText("To add a passkey, open Kaiku in your browser or in the Android app.")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Add a passkey" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Remove" }));
    expect(screen.getByText("Kaiku opens your browser to confirm with a passkey.")).toBeTruthy();
  });

  it("a pending passkey in a step-up shows its ready time", async () => {
    // Review Argon minor 2.
    list(ACTIVE);
    api.stepUpWithPasskey.mockRejectedValue(new PasskeyError("PASSKEY_PENDING", undefined, undefined, "2026-11-05T10:00:00Z"));
    render(() => <PasskeysSection />);
    fireEvent.click(await screen.findByRole("button", { name: "Remove" }));
    fireEvent.click(screen.getByRole("button", { name: "Remove passkey" }));
    expect(await screen.findByText(/This passkey is ready at/)).toBeTruthy();
  });
});
