import { describe, it, expect, vi, afterEach } from "vitest";
import { render, screen, cleanup, waitFor } from "@solidjs/testing-library";

vi.mock("@/stores/auth", () => ({
  authState: { setupRequired: true },
  clearSetupRequired: vi.fn(),
}));
vi.mock("@/lib/tauri", () => ({
  getServerUrl: () => "http://server.test",
  getAuthContext: vi.fn(),
}));

import SetupWizard from "../SetupWizard";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

function serverConfig(policy: string) {
  vi.stubGlobal(
    "fetch",
    vi.fn().mockResolvedValue(
      new Response(JSON.stringify({ server_name: "Familie", registration_policy: policy }), {
        status: 200,
        headers: { "Content-Type": "application/json" },
      }),
    ),
  );
}

describe("SetupWizard", () => {
  it("wizard_preselects_closed: closed is listed first and is the default", async () => {
    serverConfig("closed");
    render(() => <SetupWizard />);
    const select = (await screen.findByTestId("setup-wizard")).querySelector("select")!;
    const options = Array.from(select.querySelectorAll("option"));
    expect(options[0].value).toBe("closed");
    expect(options[0].textContent).toBe("Closed – only admins add people (recommended)");
    expect(select.value).toBe("closed");
  });

  it("shows the server's policy when it is another one", async () => {
    serverConfig("open");
    render(() => <SetupWizard />);
    const select = (await screen.findByTestId("setup-wizard")).querySelector("select")!;
    await waitFor(() => expect(select.value).toBe("open"));
  });
});
