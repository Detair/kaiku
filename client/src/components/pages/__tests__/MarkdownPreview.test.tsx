/**
 * MarkdownPreview with the real renderer: content appears and follows the
 * prop, code fences keep only their language class, and the diagram library
 * is loaded only for a page that contains a diagram.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { createSignal } from "solid-js";
import { render, cleanup, waitFor } from "@solidjs/testing-library";

const mermaid = vi.hoisted(() => ({ loaded: vi.fn(), initialize: vi.fn(), render: vi.fn() }));
vi.mock("mermaid", () => {
  mermaid.loaded();
  return { default: { initialize: mermaid.initialize, render: mermaid.render } };
});

import MarkdownPreview from "../MarkdownPreview";

const settle = () => new Promise((resolve) => setTimeout(resolve, 20));
const drawing = (label: string) => ({
  svg: `<svg viewBox="0 0 120 40"><style>.x{fill:red}</style><g class="node fixed inset-0"><text style="fill:red">${label}</text></g></svg>`,
});

beforeEach(() => {
  mermaid.render.mockReset();
  mermaid.render.mockImplementation(async (_id: string, code: string) => drawing(code));
});
afterEach(cleanup);

describe("MarkdownPreview content", () => {
  it("shows the rendered page", async () => {
    const { container } = render(() => <MarkdownPreview content={"# House rules\n\nBe **kind**."} />);
    await waitFor(() => expect(container.querySelector("h1")?.textContent).toContain("House rules"));
    expect(container.querySelector("h1")?.id).toBe("house-rules");
    expect(container.querySelector("strong")?.textContent).toBe("kind");
  });

  it("formats the text of a heading", async () => {
    const { container } = render(() => <MarkdownPreview content={"## **Be** `kind` & <em>fair</em>"} />);
    const heading = await waitFor(() => container.querySelector("h2")!);
    expect(heading.querySelector("strong")?.textContent).toBe("Be");
    expect(heading.querySelector("code")?.textContent).toBe("kind");
    expect(heading.textContent).toContain("Be kind & fair");
  });

  it("follows the content; the last of two fast changes wins", async () => {
    const [content, setContent] = createSignal("first");
    const { container } = render(() => <MarkdownPreview content={content()} />);
    await waitFor(() => expect(container.textContent).toContain("first"));
    setContent("second");
    setContent("third");
    await waitFor(() => expect(container.textContent).toContain("third"));
    await settle();
    expect(container.textContent).toContain("third");
    expect(container.textContent).not.toContain("second");
  });

  it("numbers equal headings per page, not across changes", async () => {
    const [content, setContent] = createSignal("## Rule\n\n## Rule");
    const { container } = render(() => <MarkdownPreview content={content()} />);
    const ids = () => [...container.querySelectorAll("h2")].map((h) => h.id);
    await waitFor(() => expect(ids()).toEqual(["rule", "rule-1"]));
    setContent("## Rule\n\n## Rule\n\nmore");
    await waitFor(() => expect(container.textContent).toContain("more"));
    expect(ids()).toEqual(["rule", "rule-1"]);
  });

  it("clears when the content becomes empty", async () => {
    const [content, setContent] = createSignal("some text");
    const { container } = render(() => <MarkdownPreview content={content()} />);
    await waitFor(() => expect(container.textContent).toContain("some text"));
    setContent("");
    await waitFor(() => expect(container.textContent).toBe(""));
  });
});

describe("MarkdownPreview classes", () => {
  it("keeps the language class of a code fence", async () => {
    const { container } = render(() => <MarkdownPreview content={"```rust\nfn main() {}\n```"} />);
    await waitFor(() => expect(container.querySelector("pre code")).toBeTruthy());
    expect(container.querySelector("pre code")!.className).toBe("language-rust");
  });

  it("removes every other class, also next to a language class", async () => {
    const { container } = render(() => (
      <MarkdownPreview
        content={
          '<code class="language-css fixed inset-0 z-50">a</code>\n\n' +
          '<code class="fixed inset-0">b</code>\n\n' +
          '<code class="language-x/50 language-[y]">c</code>\n\n' +
          '<div class="fixed inset-0">d</div>\n\n<span class="language-css">e</span>'
        }
      />
    ));
    await waitFor(() => expect(container.querySelector("span")).toBeTruthy());
    const codes = [...container.querySelectorAll("code")];
    expect(codes.map((c) => c.getAttribute("class"))).toEqual(["language-css", null, null]);
    expect(container.querySelector(".prose div")!.hasAttribute("class")).toBe(false);
    expect(container.querySelector(".prose span")!.hasAttribute("class")).toBe(false);
  });
});

// Order matters: the module mock counts the one import of the library.
describe("MarkdownPreview diagrams", () => {
  it("does not load the diagram library for a page without a diagram", async () => {
    const { container } = render(() => <MarkdownPreview content={"# Hi\n\n```rust\nfn main() {}\n```"} />);
    await waitFor(() => expect(container.querySelector("pre code")).toBeTruthy());
    await settle();
    expect(mermaid.loaded).not.toHaveBeenCalled();
  });

  it("draws a mermaid code fence in place of its source", async () => {
    const { container } = render(() => <MarkdownPreview content={"```mermaid\ngraph LR\n  A --> B\n```"} />);
    await waitFor(() => expect(container.querySelector(".mermaid-diagram svg")).toBeTruthy());
    expect(mermaid.render.mock.calls[0][1]).toBe("graph LR\n  A --> B");
    expect(mermaid.initialize).toHaveBeenCalledWith(
      expect.objectContaining({ securityLevel: "strict", startOnLoad: false, htmlLabels: false }),
    );
    const locked = mermaid.initialize.mock.calls[0][0].secure;
    expect(locked).toEqual(
      expect.arrayContaining(["secure", "securityLevel", "maxTextSize", "maxEdges", "htmlLabels", "themeCSS", "theme", "themeVariables"]),
    );
    expect(container.querySelector("pre")).toBeNull();
    expect(container.querySelector("svg text")?.textContent).toContain("A --> B");
    // Colours stay (jsdom applies inline styles only, no shadow root sheets);
    // the style block and all classes do not.
    expect(container.querySelector("svg text")?.getAttribute("fill")).toMatch(/^(red|rgb\(255, 0, 0\))$/);
    expect(container.querySelector("svg style")).toBeNull();
    expect(container.querySelector("svg [class]")).toBeNull();
  });

  it("keeps references within a drawing and drops addresses", async () => {
    mermaid.render.mockResolvedValue({
      svg:
        '<svg viewBox="0 0 10 10"><path id="own" marker-end="url(#arrow)" />' +
        '<path id="address" marker-end="url(https://example.test/a.svg#b)" />' +
        '<path id="escaped" marker-end="u\\72l(https://example.test/a.svg#b)" /></svg>',
    });
    const { container } = render(() => <MarkdownPreview content={"```mermaid\na\n```"} />);
    await waitFor(() => expect(container.querySelector("svg")).toBeTruthy());
    const marker = (id: string) => container.querySelector(`#${id}`)!.getAttribute("marker-end");
    expect(marker("own")).toBe("url(#arrow)");
    expect(marker("address")).toBeNull();
    expect(marker("escaped")).toBeNull();
  });

  it("drops a drawing that finishes after the page changed", async () => {
    let finishOld!: (value: { svg: string }) => void;
    mermaid.render.mockImplementationOnce(() => new Promise((resolve) => { finishOld = resolve; }));
    const [content, setContent] = createSignal("```mermaid\nold\n```");
    const { container } = render(() => <MarkdownPreview content={content()} />);
    await waitFor(() => expect(mermaid.render).toHaveBeenCalledTimes(1));
    setContent("```mermaid\nnew\n```");
    await waitFor(() => expect(container.querySelector("svg text")?.textContent).toBe("new"));
    finishOld(drawing("old"));
    await settle();
    expect(container.querySelectorAll("svg")).toHaveLength(1);
    expect(container.querySelector("svg text")?.textContent).toBe("new");
  });

  it("gives every drawing its own id, also across two previews", async () => {
    const page = "```mermaid\na\n```\n\n```mermaid\nb\n```";
    const { container } = render(() => (
      <>
        <MarkdownPreview content={page} />
        <MarkdownPreview content={page} />
      </>
    ));
    await waitFor(() => expect(container.querySelectorAll("svg")).toHaveLength(4));
    expect(new Set(mermaid.render.mock.calls.map(([id]) => id)).size).toBe(4);
  });

  it("keeps the source and says so when a diagram cannot be drawn", async () => {
    vi.spyOn(console, "error").mockImplementation(() => {});
    mermaid.render.mockRejectedValue(new Error("Parse error"));
    const { container } = render(() => <MarkdownPreview content={"```mermaid\nnonsense\n```"} />);
    await waitFor(() => expect(container.querySelector(".mermaid-error")).toBeTruthy());
    expect(container.querySelector("pre code")?.textContent).toContain("nonsense");
  });
});
