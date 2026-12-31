/**
 * Tests for the isolated DOMPurify factory (createIsolatedPurifier).
 *
 * Covers the two properties the security-review fix relies on:
 *  1. The shared external-link hardening hook (target=_blank + rel=noopener)
 *     runs on every instance — message links must not lose this when the
 *     renderers stopped sharing one global DOMPurify.
 *  2. Instances are isolated — a hook added to one does not affect another.
 */

import { describe, it, expect } from "vitest";
import { createIsolatedPurifier, externalAddress, LINK_URI_REGEXP } from "../sanitizer";

describe("createIsolatedPurifier", () => {
  it("hardens external links with target and rel=noopener", () => {
    const p = createIsolatedPurifier();
    const out = p.sanitize('<a href="https://evil.example/x">click</a>', {
      ALLOWED_TAGS: ["a"],
      ALLOWED_ATTR: ["href", "target", "rel"],
    });
    expect(out).toContain('target="_blank"');
    expect(out).toContain('rel="noopener noreferrer"');
  });

  it("does not add target/rel to links within the app", () => {
    const p = createIsolatedPurifier({ pageLinks: true });
    const out = p.sanitize('<a href="/pages/rules">go</a>', {
      ALLOWED_TAGS: ["a"],
      ALLOWED_ATTR: ["href", "target", "rel"],
    });
    expect(out).not.toContain("target=");
    expect(out).not.toContain("rel=");
  });

  const link = (href: string, options?: { pageLinks?: boolean }, given: Record<string, string> = {}) => {
    const a = document.createElement("a");
    a.setAttribute("href", href);
    for (const [name, value] of Object.entries(given)) a.setAttribute(name, value);
    const holder = document.createElement("div");
    holder.innerHTML = createIsolatedPurifier(options).sanitize(a.outerHTML, {
      ALLOWED_TAGS: ["a"],
      ALLOWED_ATTR: ["href", "target", "rel"],
      ALLOWED_URI_REGEXP: LINK_URI_REGEXP,
    });
    return holder.querySelector("a")!;
  };

  it.each([
    ["HTTPS://example.org/page", "https://example.org/page"],
    ["HtTp://example.org", "http://example.org/"],
    ["https:example.org", "https://example.org/"],
    ["//example.org/page", "https://example.org/page"],
    ["/\\example.org", "https://example.org/"],
    ["\\\\example.org", "https://example.org/"],
    ["  https://example.org", "https://example.org/"],
    ["\u0001https://example.org", "https://example.org/"],
    ["ht\ntps://example.org", "https://example.org/"],
    ["mailto:anna@example.org", "mailto:anna@example.org"],
    ["MAILTO:anna@example.org", "mailto:anna@example.org"],
  ])("opens %s outside the app", (href, address) => {
    expect(externalAddress(href)).toBe(address);
    const a = link(href);
    expect(a.getAttribute("target")).toBe("_blank");
    expect(a.getAttribute("rel")).toBe("noopener noreferrer");
    expect(a.getAttribute("href")).toBe(address);
  });

  it.each([
    ["/pages/rules", "/pages/rules"],
    ["/pages/rules?x=1#top", "/pages/rules?x=1#top"],
    ["/guilds/g1/pages/rules", "/guilds/g1/pages/rules"],
    ["/pages/../pages/rules", "/pages/rules"],
    ["#heading", "#heading"],
  ])("keeps the link to a page %j where asked to", (href, kept) => {
    const a = link(href, { pageLinks: true });
    expect(a.hasAttribute("target")).toBe(false);
    expect(a.getAttribute("href")).toBe(kept);
    expect(externalAddress(href)).toBeNull();
  });

  it.each([
    "/channels/1",
    "/admin",
    "/settings/connection",
    "/setup#t=1",
    "/pages",
    "/pages/",
    "/pages/../admin",
    "/pages/%2e%2e/admin",
    "/guilds/g1/library",
    "/guilds/g1/x/pages/rules",
    "?tab=1",
    "pages/rules",
    "https://own.invalid/pages/rules",
    "//own.invalid/pages/rules",
    "/\t/own.invalid/pages/rules",
    "tauri://localhost/pages/rules",
    "",
  ])("shows %j as text also among pages", (href) => {
    expect(link(href, { pageLinks: true }).hasAttribute("href")).toBe(false);
  });

  it.each([
    "/invite/abc",
    "?tab=1",
    "page",
    "javascript:alert(1)",
    "JaVaScRiPt:alert(1)",
    " javascript:alert(1)",
    "java\tscript:alert(1)",
    "data:text/html,hello",
    "ftp://example.org/file",
    "tel:+491234567",
    "https://",
  ])("shows %j as text", (href) => {
    const a = link(href);
    expect(a.hasAttribute("href")).toBe(false);
    expect(a.hasAttribute("target")).toBe(false);
    expect(externalAddress(href)).toBeNull();
  });

  it("keeps a pure anchor and never the target or rel it came with", () => {
    const given = { target: "_top", rel: "opener" };
    const anchor = link("#anchor", undefined, given);
    expect(anchor.getAttribute("href")).toBe("#anchor");
    expect(anchor.hasAttribute("target")).toBe(false);
    expect(anchor.hasAttribute("rel")).toBe(false);
    expect(link("/pages/rules", { pageLinks: true }, given).hasAttribute("target")).toBe(false);
    const outside = link("https://example.org/", undefined, given);
    expect(outside.getAttribute("target")).toBe("_blank");
    expect(outside.getAttribute("rel")).toBe("noopener noreferrer");
  });

  it("isolates hooks between instances", () => {
    const a = createIsolatedPurifier();
    const b = createIsolatedPurifier();

    // Register a class-stripping hook on instance A only.
    a.addHook("uponSanitizeAttribute", (_node, data) => {
      if (data.attrName === "class") {
        data.attrValue = "";
        data.keepAttr = false;
      }
    });

    const cfg = { ALLOWED_TAGS: ["span"], ALLOWED_ATTR: ["class"] };
    // A strips the class...
    expect(a.sanitize('<span class="keep">x</span>', cfg)).not.toContain(
      "class=",
    );
    // ...but B (isolated) is unaffected.
    expect(b.sanitize('<span class="keep">x</span>', cfg)).toContain(
      'class="keep"',
    );
  });

  it("still removes script/dangerous content (baseline XSS)", () => {
    const p = createIsolatedPurifier();
    const out = p.sanitize('<img src=x onerror=alert(1)><script>alert(2)</script>ok', {
      ALLOWED_TAGS: ["p"],
      ALLOWED_ATTR: [],
    });
    expect(out).not.toContain("onerror");
    expect(out).not.toContain("<script");
    expect(out).toContain("ok");
  });
});
