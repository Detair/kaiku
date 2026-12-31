// Addresses bots send with embeds and link buttons lead only to web and mail
// addresses; anything else is shown as text.
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, screen } from "@solidjs/testing-library";

vi.mock("@/lib/tauri", () => ({ wsSend: vi.fn() }));

import MessageComponents from "../MessageComponents";
import MessageEmbeds from "../MessageEmbeds";

afterEach(cleanup);

const REFUSED = ["javascript:alert(1)", " JavaScript:alert(1)", "data:text/html,x", "/invite/abc", "tel:123"];

describe("links from bots", () => {
  it("an embed title links to a web address", () => {
    render(() => <MessageEmbeds embeds={[{ title: "News", url: "HTTPS://example.org/a" }]} />);
    expect(screen.getByRole("link", { name: "News" }).getAttribute("href")).toBe("https://example.org/a");
  });

  it("a link button opens a web address", () => {
    render(() => (
      <MessageComponents
        messageId="m1"
        rows={[{ components: [{ type: "button", style: "link", label: "Go", url: "//example.org" }] }]}
      />
    ));
    expect(screen.getByRole("link", { name: "Go" }).getAttribute("href")).toBe("https://example.org/");
  });

  it.each(REFUSED)("%j is shown as text", (url) => {
    render(() => (
      <>
        <MessageEmbeds embeds={[{ title: "News", url }]} />
        <MessageComponents
          messageId="m1"
          rows={[{ components: [{ type: "button", style: "link", label: "Go", url }] }]}
        />
      </>
    ));
    expect(document.querySelector("a")).toBeNull();
    expect(screen.getByText("News")).toBeTruthy();
    expect(screen.getByText("Go")).toBeTruthy();
  });
});
