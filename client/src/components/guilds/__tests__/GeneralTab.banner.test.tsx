/** The banner field: an uploaded banner (a path of the server) and an https address. */
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@solidjs/testing-library";

const m = vi.hoisted(() => ({
  toast: vi.fn(),
  getGuildSettings: vi.fn(),
  updateGuildSettings: vi.fn(),
}));

vi.mock("@/lib/tauri", () => ({
  getGuildSettings: m.getGuildSettings,
  updateGuildSettings: m.updateGuildSettings,
  dismissDiscoveryPrompt: vi.fn(),
}));
vi.mock("@/components/ui/Toast", () => ({ showToast: m.toast }));
vi.mock("@/stores/guilds", () => ({ isGuildOwner: () => true }));
vi.mock("@/stores/auth", () => ({ authState: { user: { id: "me" } } }));
vi.mock("@/stores/permissions", () => ({ memberHasPermission: () => true }));
vi.mock("@/stores/serverFeatures", () => ({ isGuildDiscoveryOff: () => false }));
vi.mock("../ServerNameSection", () => ({ default: () => null }));

import GeneralTab from "../GeneralTab";

const UPLOADED = "/api/files/guilds/g1/banner-1.png";

async function openWith(banner: string): Promise<HTMLInputElement> {
  m.getGuildSettings.mockResolvedValue({
    threads_enabled: true,
    discoverable: true,
    tags: [],
    banner_url: banner,
    discovery_prompt_dismissed: true,
  });
  render(() => <GeneralTab guildId="g1" />);
  return (await screen.findByDisplayValue(banner)) as HTMLInputElement;
}

const save = () => {
  const buttons = screen.getAllByRole("button", { name: "Save" });
  fireEvent.click(buttons[buttons.length - 1]!);
};

beforeEach(() => {
  vi.clearAllMocks();
  m.updateGuildSettings.mockImplementation(async (_id: string, change: object) => ({
    threads_enabled: true,
    discoverable: true,
    tags: [],
    ...change,
  }));
});
afterEach(cleanup);

describe("GeneralTab banner", () => {
  it("shows an uploaded banner and keeps it when nothing was changed", async () => {
    await openWith(UPLOADED);
    expect(screen.getByAltText("Banner preview").getAttribute("src")).toBe(UPLOADED);

    save();
    await waitFor(() => expect(m.toast).toHaveBeenCalled());
    expect(m.toast.mock.calls[0]![0]).toMatchObject({ type: "success" });
    expect(m.updateGuildSettings).not.toHaveBeenCalled();
  });

  it("replaces it by an https address, and refuses other paths", async () => {
    const field = await openWith(UPLOADED);

    fireEvent.input(field, { target: { value: "/api/files/guilds/other/banner.png" } });
    expect(screen.queryByAltText("Banner preview")).toBeNull();
    save();
    expect(m.toast.mock.calls[0]![0]).toMatchObject({ type: "error" });
    expect(m.updateGuildSettings).not.toHaveBeenCalled();

    fireEvent.input(field, { target: { value: "https://cdn.example/b.png" } });
    save();
    await waitFor(() => expect(m.updateGuildSettings).toHaveBeenCalledWith("g1", { banner_url: "https://cdn.example/b.png" }));
  });
});
