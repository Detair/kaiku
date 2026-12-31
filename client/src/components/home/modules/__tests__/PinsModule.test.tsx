import { afterEach, expect, it, vi } from "vitest";
import { cleanup, render, screen } from "@solidjs/testing-library";

const pin = (id: string, content: string) => ({ id, pin_type: "link", content, title: null });
vi.mock("@/stores/pins", () => ({
  pins: () => [pin("1", "https://example.org/a"), pin("2", "javascript:alert(1)"), pin("3", "/invite/abc")],
  loadPins: vi.fn(async () => {}),
  createPin: vi.fn(),
  deletePin: vi.fn(),
  updatePin: vi.fn(),
}));
vi.mock("../CollapsibleModule", () => ({ default: (p: { children: unknown }) => p.children }));

import PinsModule from "../PinsModule";

afterEach(cleanup);

it("a pinned link opens only a web or mail address, anything else is text", () => {
  render(() => <PinsModule />);
  const links = [...document.querySelectorAll("a")].map((a) => a.getAttribute("href"));
  expect(links).toEqual(["https://example.org/a"]);
  expect(screen.getByText("javascript:alert(1)")).toBeTruthy();
  expect(screen.getByText("/invite/abc")).toBeTruthy();
});
