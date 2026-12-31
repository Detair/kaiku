/**
 * Secure Markdown Preview Component
 *
 * Renders markdown with DOMPurify sanitization and Mermaid diagram support.
 *
 * Security: All HTML is sanitized using DOMPurify with a strict allowlist
 * before rendering. This is the recommended approach for rendering user-
 * generated markdown content safely.
 */

import { createEffect, createMemo, onCleanup, Show } from "solid-js";
import { Marked } from "marked";
import { createIsolatedPurifier, LINK_URI_REGEXP } from "@/lib/sanitizer";

// Mermaid (~1.8MB) is loaded only when a rendered page contains a diagram.
type Mermaid = (typeof import("mermaid"))["default"];
let mermaidReady: Promise<Mermaid> | undefined;
// The SVG refers to its own parts by id, so ids are unique across all previews.
let drawingCount = 0;

function loadMermaid(): Promise<Mermaid> {
  mermaidReady ??= import("mermaid")
    .then(({ default: mermaid }) => {
      mermaid.initialize({
        startOnLoad: false,
        securityLevel: "strict",
        // What a diagram's own settings cannot change: mermaid's defaults,
        // everything that takes CSS, and the colours, which have to fit the
        // dark box of `.mermaid-diagram`.
        secure: [
          "secure",
          "securityLevel",
          "startOnLoad",
          "maxTextSize",
          "suppressErrorRendering",
          "maxEdges",
          "htmlLabels",
          "themeCSS",
          "fontFamily",
          "altFontFamily",
          "theme",
          "themeVariables",
          "darkMode",
        ],
        // A diagram with a mistake is reported below, not drawn as an error picture.
        suppressErrorRendering: true,
        // HTML labels sit in <foreignObject>, which MERMAID_SVG_CONFIG removes.
        htmlLabels: false,
        theme: "dark",
        fontFamily: "inherit",
      });
      return mermaid;
    })
    .catch((err) => {
      mermaidReady = undefined; // try the download again for the next diagram
      throw err;
    });
  return mermaidReady;
}

// DOMPurify configuration - allowlist approach (passed inline, not via setConfig)
const ALLOWED_TAGS = [
  "p",
  "br",
  "strong",
  "em",
  "b",
  "i",
  "u",
  "s",
  "del",
  "code",
  "pre",
  "kbd",
  "samp",
  "var",
  "h1",
  "h2",
  "h3",
  "h4",
  "h5",
  "h6",
  "ul",
  "ol",
  "li",
  "dl",
  "dt",
  "dd",
  "blockquote",
  "hr",
  "a",
  "img",
  "table",
  "thead",
  "tbody",
  "tfoot",
  "tr",
  "th",
  "td",
  "div",
  "span",
  "sup",
  "sub",
  "details",
  "summary",
];

const ALLOWED_ATTR = [
  "href",
  "src",
  "alt",
  "title",
  // Only `language-*` on <code> survives, see the class hook below.
  "class",
  "id",
  "target",
  "rel",
  "width",
  "height",
  "colspan",
  "rowspan",
  "align",
  "open",
];

/** Generate a GitHub-style slug from heading text, handling duplicates. */
function slugify(text: string, seen: Map<string, number>): string {
  const slug = text
    .toLowerCase()
    .trim()
    .replace(/[^\w\s-]/g, "")
    .replace(/\s+/g, "-");
  const count = seen.get(slug) ?? 0;
  seen.set(slug, count + 1);
  // Escape quotes for safe use in HTML attributes (defense-in-depth)
  const result = count === 0 ? slug : `${slug}-${count}`;
  return result.replace(/"/g, "");
}

// Note: Each MarkdownPreview instance creates its own Marked parser to avoid
// shared mutable state between simultaneous instances.

/** Add hover anchor links to headings in the rendered DOM. */
function addHeadingAnchors(container: HTMLElement): void {
  const headings = container.querySelectorAll(
    "h1[id], h2[id], h3[id], h4[id], h5[id], h6[id]",
  );
  for (const heading of headings) {
    // Skip if anchor already added
    if (heading.querySelector(".heading-anchor")) continue;

    const id = heading.getAttribute("id");
    if (!id) continue;

    const anchor = document.createElement("a");
    anchor.className = "heading-anchor";
    anchor.href = `#${id}`;
    anchor.textContent = "#";
    anchor.setAttribute("aria-label", `Link to ${heading.textContent}`);
    anchor.style.cssText =
      "margin-left:0.5em;color:#71717a;text-decoration:none;opacity:0;transition:opacity 0.15s;font-weight:normal;";
    anchor.addEventListener("click", (e) => {
      e.preventDefault();
      const url = new URL(window.location.href);
      url.hash = id;
      navigator.clipboard.writeText(url.toString()).catch((err) => {
        console.warn("Failed to copy heading URL to clipboard:", err);
      });
      history.replaceState(null, "", url.toString());
      heading.scrollIntoView({ behavior: "smooth" });
    });
    (heading as HTMLElement).addEventListener("mouseenter", () => {
      anchor.style.opacity = "1";
    });
    (heading as HTMLElement).addEventListener("mouseleave", () => {
      anchor.style.opacity = "0";
    });
    heading.appendChild(anchor);
  }
}

// Inline config passed to each sanitize() call — avoids global setConfig pollution
const MARKDOWN_PURIFY_CONFIG = {
  ALLOWED_TAGS,
  ALLOWED_ATTR,
  ALLOWED_URI_REGEXP: LINK_URI_REGEXP,
  ALLOW_DATA_ATTR: false,
  ADD_ATTR: ["target"],
};

// Isolated DOMPurify instance. The shared external-link hardening hook
// (target=_blank + rel=noopener) is pre-registered by createIsolatedPurifier;
// hooks added here do not leak into other sanitization contexts (e.g. the
// message renderer) and vice-versa. Pages have addresses of their own
// (`/pages/…`, `/guilds/…/pages/…`), so one may link to another.
const purifier = createIsolatedPurifier({ pageLinks: true });

// Arbitrary classes on user-authored page content could pull in utility CSS
// (e.g. `fixed inset-0 z-50`) for clickjacking / UI-redress. Only the
// `language-<word>` of a code fence may pass; it marks the diagrams.
const LANGUAGE_CLASS = /^language-[\w-]+$/;
purifier.addHook("uponSanitizeAttribute", (node, data) => {
  if (data.attrName !== "class") return;
  const kept =
    node.nodeName === "CODE"
      ? data.attrValue.split(/\s+/).filter((cls) => LANGUAGE_CLASS.test(cls))
      : [];
  data.attrValue = kept.join(" ");
  if (kept.length === 0) data.keepAttr = false;
});

// Diagrams have their own instance: the class rule above is for page text.
const svgPurifier = createIsolatedPurifier();
// A drawing refers to its own parts (`url(#arrow)`), never to an address. A
// backslash could spell `url` as a CSS escape.
svgPurifier.addHook("uponSanitizeAttribute", (_node, data) => {
  if (/\\|url\((?!\s*["']?#)/i.test(data.attrValue)) data.keepAttr = false;
});

// SVG-specific sanitization for mermaid diagrams — explicit allowlist (not additive).
// foreignObject, script, and style are excluded as XSS/CSS-injection vectors.
// DOMPurify does NOT sanitize CSS content inside <style> elements, so allowing
// <style> would permit arbitrary CSS injection (data exfiltration via url(),
// UI redressing via position:fixed). `class` is excluded as well: the classes
// only served that <style> block. Mermaid diagrams render via inline SVG
// presentation attributes instead, see sanitizeDrawing.
const MERMAID_SVG_CONFIG = {
  ALLOWED_TAGS: [
    "svg",
    "g",
    "path",
    "rect",
    "circle",
    "ellipse",
    "line",
    "polyline",
    "polygon",
    "text",
    "tspan",
    "defs",
    "marker",
    "clipPath",
    "title",
    "desc",
  ],
  ALLOWED_ATTR: [
    "viewBox",
    "d",
    "fill",
    "stroke",
    "stroke-width",
    "stroke-dasharray",
    "fill-opacity",
    "transform",
    "x",
    "y",
    "dx",
    "dy",
    "x1",
    "y1",
    "x2",
    "y2",
    "cx",
    "cy",
    "r",
    "rx",
    "ry",
    "points",
    "font-size",
    "font-family",
    "font-weight",
    "text-anchor",
    "dominant-baseline",
    "marker-end",
    "marker-start",
    "refX",
    "refY",
    "markerWidth",
    "markerHeight",
    "markerUnits",
    "orient",
    "xmlns",
    "preserveAspectRatio",
    "id",
    "width",
    "height",
    "clip-path",
    "opacity",
  ],
  FORBID_TAGS: ["foreignObject", "script", "style"],
  ALLOW_DATA_ATTR: false,
};

// The same drawing while its look is worked out, inside a shadow root only.
const MERMAID_STYLED_CONFIG = {
  ...MERMAID_SVG_CONFIG,
  ALLOWED_TAGS: [...MERMAID_SVG_CONFIG.ALLOWED_TAGS, "style"],
  ALLOWED_ATTR: [...MERMAID_SVG_CONFIG.ALLOWED_ATTR, "class", "style"],
  FORBID_TAGS: ["foreignObject", "script"],
};

/** What a diagram's <style> block decides about its look. */
const PAINT_PROPERTIES = [
  "fill",
  "fill-opacity",
  "stroke",
  "stroke-width",
  "stroke-dasharray",
  "opacity",
  "font-family",
  "font-size",
  "font-weight",
  "text-anchor",
  "dominant-baseline",
];

/**
 * Sanitize a mermaid SVG and keep its look. Mermaid colours a drawing with a
 * <style> block, which must not reach the page; without it every shape is
 * black. So the browser applies the block inside a hidden shadow root, which
 * its rules cannot leave, and the result is copied into plain attributes.
 */
function sanitizeDrawing(svg: string): string {
  const host = document.createElement("div");
  host.style.display = "none";
  const root = host.attachShadow({ mode: "closed" });
  root.innerHTML = svgPurifier.sanitize(svg, MERMAID_STYLED_CONFIG);
  document.body.appendChild(host);
  try {
    for (const el of root.querySelectorAll("svg, svg :not(style)")) {
      const look = getComputedStyle(el);
      for (const property of PAINT_PROPERTIES) {
        const value = look.getPropertyValue(property);
        // Colours only: an address would load something from elsewhere.
        if (value && !value.includes("url(")) el.setAttribute(property, value);
      }
    }
    return svgPurifier.sanitize(root.innerHTML, MERMAID_SVG_CONFIG);
  } finally {
    host.remove();
  }
}

interface MarkdownPreviewProps {
  content: string;
  class?: string;
}

export default function MarkdownPreview(props: MarkdownPreviewProps) {
  let containerRef: HTMLDivElement | undefined;

  // Per-component Marked instance avoids global state mutation between instances.
  // `use()` stacks extensions, so the renderer is registered once and the slug
  // counts are cleared before each parse.
  const headingSlugs = new Map<string, number>();
  const parser = new Marked({
    gfm: true,
    breaks: true,
    renderer: {
      heading({ tokens, text, depth }) {
        const id = slugify(text, headingSlugs);
        return `<h${depth} id="${id}">${this.parser.parseInline(tokens)}</h${depth}>`;
      },
    },
  });

  // The sanitized page, or null when it could not be rendered. A memo, so the
  // page is in the DOM before the effects below look for diagrams and headings.
  const html = createMemo<string | null>(() => {
    const content = props.content;
    if (!content) return "";
    try {
      headingSlugs.clear();
      const rawHtml = parser.parse(content, { async: false });
      // Sanitize HTML using DOMPurify with inline config (not global setConfig)
      return purifier.sanitize(rawHtml, MARKDOWN_PURIFY_CONFIG);
    } catch (err) {
      console.error("Markdown parsing error:", err);
      return null;
    }
  });

  // Render mermaid diagrams after HTML is set. A drawing that finishes after
  // the page changed (or closed) is dropped.
  createEffect(() => {
    const currentHtml = html();
    let stale = false;
    onCleanup(() => {
      stale = true;
    });
    if (!currentHtml || !containerRef) return;

    // Find and render mermaid code blocks
    const codeBlocks = containerRef.querySelectorAll("pre code.language-mermaid");

    codeBlocks.forEach(async (block) => {
      const code = block.textContent || "";
      const pre = block.parentElement;
      if (!pre || !code.trim()) return;

      try {
        const id = `mermaid-${++drawingCount}`;
        const mermaid = await loadMermaid();
        if (stale) return;
        const { svg } = await mermaid.render(id, code.trim());

        if (stale) return; // DOM has been replaced, skip modification

        // Replace the code block with sanitized SVG from mermaid
        const wrapper = document.createElement("div");
        wrapper.className = "mermaid-diagram";
        // Security: SVG is sanitized through DOMPurify with strict SVG-only allowlist
        wrapper.innerHTML = sanitizeDrawing(svg);
        // The drawing fills its box; do not blow a small one up to page width.
        const drawing = wrapper.querySelector("svg");
        const width = Number(drawing?.getAttribute("viewBox")?.split(/[\s,]+/)[2]);
        if (drawing && width > 0) drawing.style.maxWidth = `${width}px`;
        pre.replaceWith(wrapper);
      } catch (err) {
        if (stale) return;

        console.error("Mermaid rendering error:", err);
        // Leave the code block as-is if mermaid fails
        const errorDiv = document.createElement("div");
        errorDiv.className =
          "mermaid-error text-text-primary text-sm p-2 bg-status-error/15 rounded";
        errorDiv.textContent = "Failed to render diagram";
        pre.appendChild(errorDiv);
      }
    });
  });

  // Add anchor links to headings after HTML is rendered
  createEffect(() => {
    html(); // Track html changes
    if (!containerRef) return;
    // Small delay to ensure DOM is updated
    requestAnimationFrame(() => {
      if (containerRef) addHeadingAnchors(containerRef);
    });
  });

  return (
    <div class={`markdown-preview ${props.class || ""}`}>
      <Show when={html() === null}>
        <div class="text-text-primary text-sm p-2 bg-status-error/15 rounded mb-2">
          Failed to render markdown
        </div>
      </Show>
      {/*
        Security: innerHTML is safe here because all content is sanitized
        through DOMPurify with a strict allowlist before being set.
        This is the recommended pattern for rendering markdown.
      */}
      <div
        ref={containerRef}
        class="prose prose-invert prose-sm max-w-none"
        // eslint-disable-next-line solid/no-innerhtml -- sanitized via DOMPurify with MARKDOWN_PURIFY_CONFIG, see html memo above
        innerHTML={html() ?? ""}
      />
    </div>
  );
}
