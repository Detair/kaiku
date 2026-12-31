import DOMPurify from "dompurify";

/** Stands for the app's own address: what still names it is a link within the app. */
const OWN_BASE = "https://own.invalid/";
const EXTERNAL_SCHEMES = ["http:", "https:", "mailto:"];

/**
 * The full address of a link that leaves the app, `null` for one within it.
 * Parsed like the browser does, so neither the case of the scheme nor
 * whitespace or backslashes make a difference. Not resolved against
 * `window.location`: the desktop app's own scheme would hide `//host` links.
 */
function externalAddress(href: string): string | null {
  let url: URL;
  try {
    url = new URL(href);
  } catch {
    try {
      url = new URL(href, OWN_BASE);
    } catch {
      return null;
    }
    if (url.origin === new URL(OWN_BASE).origin) return null;
  }
  return EXTERNAL_SCHEMES.includes(url.protocol) ? url.href : null;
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
 * The shared external-link hook — `target="_blank"` +
 * `rel="noopener noreferrer"` on every web and mail link, so it opens outside
 * the app and the page it opens has no handle on this window — is
 * pre-registered here so every context gets it consistently.
 * Callers add any context-specific hooks (e.g. a class-value allowlist) to the
 * returned instance.
 */
export function createIsolatedPurifier() {
  const purifier = DOMPurify(window);

  purifier.addHook("afterSanitizeAttributes", (node) => {
    const el = node as Element;
    if (el.tagName === "A") {
      const address = externalAddress(el.getAttribute("href") || "");
      if (address !== null) {
        // The full address: `//host` means another scheme in the desktop app.
        el.setAttribute("href", address);
        el.setAttribute("target", "_blank");
        el.setAttribute("rel", "noopener noreferrer");
      }
    }
  });

  return purifier;
}
