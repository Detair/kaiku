import DOMPurify from "dompurify";

/** Stands for the app's own address: what still names it is a link within the app. */
const OWN_BASE = "https://own.invalid/";
const OWN_ORIGIN = new URL(OWN_BASE).origin;
const EXTERNAL_SCHEMES = ["http:", "https:", "mailto:"];

/**
 * DOMPurify's `ALLOWED_URI_REGEXP` for links that people wrote: `http`,
 * `https`, `mailto` or no scheme at all. The link hook decides the rest.
 */
export const LINK_URI_REGEXP = /^(?:(?:https?|mailto):|[^a-z]|[a-z+.-]+(?:[^a-z+.\-:]|$))/i;

/** Parsed like the browser does; a link without a host is resolved to `OWN_BASE`. */
function parseLink(href: string): URL | null {
  try {
    return new URL(href);
  } catch {
    try {
      return new URL(href, OWN_BASE);
    } catch {
      return null;
    }
  }
}

/**
 * The one check for links that come from people or from the server: the full
 * address of a web or mail link, `null` for everything else (a link within
 * the app, another scheme). Neither the case of the scheme nor whitespace or
 * backslashes make a difference. Not resolved against `window.location`: the
 * desktop app's own scheme would hide `//host` links.
 */
export function externalAddress(href: string | null | undefined): string | null {
  const url = href ? parseLink(href) : null;
  if (!url || url.origin === OWN_ORIGIN) return null;
  return EXTERNAL_SCHEMES.includes(url.protocol) ? url.href : null;
}

/** The routes of information pages (`App.tsx`). */
const PAGE_BASE = "https://pages.invalid/";
const PAGE_ROUTE = /^\/(?:guilds\/[^/]+\/)?pages\/[^/]+\/?$/;

/**
 * The address of an information page of this app, `null` for any other link:
 * only a path, no scheme and no host, not even the app's own.
 */
function pageAddress(href: string): string | null {
  if (!href.startsWith("/")) return null;
  let url: URL;
  try {
    // Another base than `OWN_BASE`, so a link that names that host is not one.
    url = new URL(href, PAGE_BASE);
  } catch {
    return null;
  }
  if (url.origin !== new URL(PAGE_BASE).origin || !PAGE_ROUTE.test(url.pathname)) return null;
  return url.pathname + url.search + url.hash;
}

/**
 * Create an **isolated** DOMPurify instance.
 *
 * `DOMPurify.addHook` registers hooks on the shared default instance, so a hook
 * added by one consumer runs on *every* `sanitize()` call across the app. That
 * cross-contamination is fragile: e.g. the message renderer's class allowlist
 * would silently strip classes in the wiki-page renderer, and each context ends
 * up depending on hooks another module happens to register. Giving every
 * consumer its own instance makes each sanitization self-contained.
 *
 * The shared link hook is pre-registered here so every context gets it
 * consistently: a web or mail link gets `target="_blank"` and
 * `rel="noopener noreferrer"`, so it opens outside the app and the page it
 * opens has no handle on this window; `target` and `rel` of the input are
 * never kept. A pure `#…` anchor stays. Any other link loses its address and
 * is shown as text; with `pageLinks` (information pages, whose authors link
 * from one to another) a link to another page is kept.
 * Callers add any context-specific hooks (e.g. a class-value allowlist) to the
 * returned instance.
 */
export function createIsolatedPurifier(options: { pageLinks?: boolean } = {}) {
  const purifier = DOMPurify(window);

  purifier.addHook("afterSanitizeAttributes", (node) => {
    const el = node as Element;
    if (el.tagName.toUpperCase() !== "A") return;
    const href = el.getAttribute("href") ?? "";
    el.removeAttribute("target");
    el.removeAttribute("rel");
    const address = externalAddress(href);
    if (address !== null) {
      // The full address: `//host` means another scheme in the desktop app.
      el.setAttribute("href", address);
      el.setAttribute("target", "_blank");
      el.setAttribute("rel", "noopener noreferrer");
      return;
    }
    if (href.startsWith("#")) return;
    const page = options.pageLinks === true ? pageAddress(href) : null;
    if (page === null) el.removeAttribute("href");
    else el.setAttribute("href", page);
  });

  return purifier;
}
