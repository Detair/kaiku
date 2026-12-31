import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, cleanup, fireEvent, waitFor } from "@solidjs/testing-library";

const store = vi.hoisted(() => ({ authState: { setupRequired: true }, clearSetupRequired: vi.fn() }));
vi.mock("@/stores/auth", () => store);
const httpRequest = vi.hoisted(() => vi.fn());
vi.mock("@/lib/tauri/common", async (orig) => ({ ...(await orig<object>()), httpRequest }));

import SetupWizard from "../SetupWizard";
import { HttpError } from "@/lib/tauri/common";

beforeEach(() => {
  httpRequest.mockReset();
  store.clearSetupRequired.mockReset();
});
afterEach(cleanup);

/** The server's config, and its answer to finishing the setup. */
function server(policy: string, complete: () => Promise<unknown> = async () => null) {
  httpRequest.mockImplementation(async (_method: string, path: string) =>
    path === "/api/setup/config" ? { server_name: "Familie", registration_policy: policy } : complete(),
  );
}

async function openWizard() {
  render(() => <SetupWizard />);
  const wizard = await screen.findByTestId("setup-wizard");
  await waitFor(() => expect((screen.getByTestId("setup-server-name") as HTMLInputElement).value).toBe("Familie"));
  return wizard.querySelector("select")!;
}

describe("SetupWizard", () => {
  it("wizard_preselects_closed: closed is listed first and is the default", async () => {
    server("closed");
    const select = await openWizard();
    const options = Array.from(select.querySelectorAll("option"));
    expect(options.map((o) => o.value)).toEqual(["closed", "open"]);
    expect(options[0].textContent).toBe("Closed – only admins add people (recommended)");
    expect(select.value).toBe("closed");
  });

  it("shows the server's policy when it is open", async () => {
    server("open");
    expect((await openWizard()).value).toBe("open");
  });

  it("treats a stored invite-only policy as closed and saves it so", async () => {
    server("invite_only");
    expect((await openWizard()).value).toBe("closed");
    fireEvent.click(screen.getByTestId("setup-complete"));
    await waitFor(() => expect(store.clearSetupRequired).toHaveBeenCalled());
    expect(httpRequest).toHaveBeenLastCalledWith("POST", "/api/setup/complete", {
      server_name: "Familie",
      registration_policy: "closed",
    });
  });

  it("says why opening registration was refused, in our own words", async () => {
    server("closed", async () => {
      throw new HttpError(403, "raw server text", "FULL_SESSION_REQUIRED");
    });
    fireEvent.change(await openWizard(), { target: { value: "open" } });
    fireEvent.click(screen.getByTestId("setup-complete"));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("needs a sign-in with a passkey");
    expect(alert.textContent).not.toContain("raw server text");
    expect(store.clearSetupRequired).not.toHaveBeenCalled();
  });

  it("closes when another admin finished the setup", async () => {
    server("closed", async () => {
      throw new HttpError(403, "x", "SETUP_ALREADY_COMPLETE");
    });
    await openWizard();
    fireEvent.click(screen.getByTestId("setup-complete"));
    await waitFor(() => expect(store.clearSetupRequired).toHaveBeenCalled());
  });

  it("offers another try when the setup cannot be loaded", async () => {
    httpRequest.mockRejectedValueOnce(new TypeError("Failed to fetch"));
    render(() => <SetupWizard />);
    const retry = await screen.findByRole("button", { name: "Try again" });
    server("closed");
    fireEvent.click(retry);
    await waitFor(() => expect((screen.getByTestId("setup-server-name") as HTMLInputElement).value).toBe("Familie"));
    expect(screen.queryByRole("alert")).toBeNull();
  });
});
