/** The audit log stays readable when the acting person was deleted. */
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { render, screen, cleanup } from "@solidjs/testing-library";

const api = vi.hoisted(() => ({ adminGetAuditLog: vi.fn() }));
vi.mock("@/lib/tauri", async () => {
  const common = await vi.importActual<typeof import("@/lib/tauri/common")>("@/lib/tauri/common");
  return { HttpError: common.HttpError, ...api };
});

import AuditLogPanel from "../AuditLogPanel";
import { resetAdminState } from "@/stores/admin";

const entry = (id: string, actor_id: string | null, actor_username: string | null) => ({
  id,
  actor_id,
  actor_username,
  action: "admin.users.ban",
  target_type: null,
  target_id: null,
  details: null,
  ip_address: null,
  created_at: "2026-01-01T00:00:00Z",
});

beforeEach(() => resetAdminState());
afterEach(cleanup);

describe("AuditLogPanel actor", () => {
  it("names the person, falls back to the id, and says when the account is deleted", async () => {
    const items = [entry("1", "u-1", "anna"), entry("2", "12345678-aaaa", null), entry("3", null, null)];
    api.adminGetAuditLog.mockResolvedValue({ items, total: 3, limit: 20, offset: 0 });
    render(() => <AuditLogPanel />);
    expect(await screen.findByText("anna")).toBeTruthy();
    expect(screen.getByText("12345678...")).toBeTruthy();
    expect(screen.getByText("Deleted account")).toBeTruthy();
  });
});
