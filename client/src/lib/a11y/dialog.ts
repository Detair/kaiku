/**
 * Dialog keyboard and focus basics.
 *
 * `createDialog` gives a modal the behaviour screen-reader and keyboard users
 * expect: Escape closes it (and goes no further), Tab and Shift+Tab stay
 * inside it, focus moves in on open and returns to the opener on close.
 *
 * Spread `dialogProps` on the dialog element, pass `ref` as its `ref`, and put
 * `id={titleId}` on its visible heading.
 *
 * A field inside that handles Escape itself (an inline rename) marks itself
 * `data-escape-local`: Escape there reaches the field, not the dialog.
 *
 * Something that must stay usable while a dialog is open (a ringing call)
 * marks itself `data-beside-dialog`: Tab goes from the dialog to it and back.
 */

import { createSignal, createUniqueId, onCleanup, onMount } from "solid-js";

export interface DialogOptions {
  onClose: () => void;
  /** Element to focus on open. Defaults to the first focusable, else the dialog. */
  initialFocus?: () => HTMLElement | undefined;
  /**
   * Where focus goes back on close, when the dialog opens later than it was
   * asked for (a window whose code had to load first). Defaults to the
   * element that has focus when the dialog is set up.
   */
  opener?: Element | null;
}

export interface DialogHandle {
  ref: (el: HTMLElement) => void;
  titleId: string;
  dialogProps: {
    role: "dialog";
    "aria-modal": "true";
    "aria-labelledby": string;
    tabIndex: -1;
  };
}

const FOCUSABLE = [
  "a[href]",
  "button:not([disabled])",
  'input:not([disabled]):not([type="hidden"])',
  "select:not([disabled])",
  "textarea:not([disabled])",
  "[tabindex]",
]
  .map((sel) => `${sel}:not([tabindex="-1"])`)
  .join(", ");

function focusableIn(root: HTMLElement): HTMLElement[] {
  return Array.from(root.querySelectorAll<HTMLElement>(FOCUSABLE)).filter(
    (el) => !el.hasAttribute("hidden") && el.getAttribute("aria-hidden") !== "true",
  );
}

const OVERLAY = "[role=menu], [role=listbox], [role=dialog], [data-overlay]";

/**
 * Tab across the edge between the dialog and what sits beside it. Returns
 * whether it moved the focus; steps within either are left to the browser.
 */
function moveBeside(e: KeyboardEvent, inside: HTMLElement[], beside: HTMLElement[]): boolean {
  const active = document.activeElement as HTMLElement | null;
  const from = active && beside.includes(active) ? beside : inside;
  const to = from === beside ? inside : beside;
  if (to.length === 0) return false;
  const edge = e.shiftKey ? from[0] : from[from.length - 1];
  if (active !== edge) {
    // Inside the overlay the dialog must not pull the focus back.
    return from === beside;
  }
  e.preventDefault();
  (e.shiftKey ? to[to.length - 1] : to[0]).focus();
  return true;
}

interface OpenDialog {
  el: () => HTMLElement | undefined;
  handleKey: (e: KeyboardEvent) => void;
}

// Open dialogs, oldest first. Only the last one reacts to the keyboard.
const openDialogs: OpenDialog[] = [];
const [openCount, setOpenCount] = createSignal(0);

/** Whether any dialog is open (reactive). */
export const dialogOpen = () => openCount() > 0;

// One capture-phase listener on document serves all open dialogs, so Escape and
// Tab keep working when focus is on the body (after a backdrop click) or the
// focused node was removed, and Escape never reaches page-level shortcuts.
const onDocumentKeyDown = (e: KeyboardEvent) => {
  openDialogs[openDialogs.length - 1]?.handleKey(e);
};

function register(d: OpenDialog) {
  if (openDialogs.length === 0) {
    document.addEventListener("keydown", onDocumentKeyDown, true);
  }
  openDialogs.push(d);
  setOpenCount(openDialogs.length);
}

function unregister(d: OpenDialog) {
  const i = openDialogs.indexOf(d);
  if (i >= 0) openDialogs.splice(i, 1);
  setOpenCount(openDialogs.length);
  if (openDialogs.length === 0) {
    document.removeEventListener("keydown", onDocumentKeyDown, true);
  }
}

export function createDialog(opts: DialogOptions): DialogHandle {
  const titleId = `dialog-title-${createUniqueId()}`;
  // Component setup runs while the opener (button, menu item) still has focus.
  // Focus on the page itself is no opener: a window whose code loads on
  // demand mounts after its menu item is gone, and "back to the page" would
  // leave the focus nowhere. Closing then uses the fallback below.
  const focused =
    opts.opener !== undefined
      ? opts.opener
      : typeof document !== "undefined"
        ? document.activeElement
        : null;
  const opener =
    focused instanceof HTMLElement && focused !== document.body ? focused : null;
  let el: HTMLElement | undefined;

  const handleKey = (e: KeyboardEvent) => {
    if (!el) return;
    if (e.key === "Escape") {
      // Focus in a popup outside the dialog (portaled context menu, emoji
      // picker): Escape belongs to that popup, the dialog stays open.
      const active = document.activeElement;
      const popup =
        active && !el.contains(active) ? active.closest(`${OVERLAY}, [data-context-menu]`) : null;
      if (popup && !openDialogs.some((d) => d.el() === popup)) return;
      // An open context menu above the dialog closes first, even though it
      // does not hold focus (W1).
      if (document.querySelector("[data-context-menu]")) return;
      // A field that handles Escape itself (inline rename: Escape cancels
      // the rename) keeps it; the next Escape closes the dialog (K2).
      if (active instanceof Element && active.closest("[data-escape-local]")) return;
      e.preventDefault();
      e.stopPropagation();
      opts.onClose();
      return;
    }
    if (e.key !== "Tab") return;
    const inside = focusableIn(el);
    const beside = Array.from(
      document.querySelectorAll<HTMLElement>("[data-beside-dialog]"),
    ).flatMap(focusableIn);
    if (beside.length > 0 && moveBeside(e, inside, beside)) return;
    const items = inside;
    if (items.length === 0) {
      e.preventDefault();
      el.focus();
      return;
    }
    const first = items[0];
    const last = items[items.length - 1];
    const active = document.activeElement;
    // Focus inside some other overlay (portaled menu, picker): leave it alone.
    const overlay = active && !el.contains(active) ? active.closest(OVERLAY) : null;
    if (overlay && !openDialogs.some((d) => d.el() === overlay)) return;
    if (!active || !el.contains(active) || active === el) {
      e.preventDefault();
      (e.shiftKey ? last : first).focus();
    } else if (e.shiftKey && active === first) {
      e.preventDefault();
      last.focus();
    } else if (!e.shiftKey && active === last) {
      e.preventDefault();
      first.focus();
    }
  };

  const entry: OpenDialog = { el: () => el, handleKey };

  const focusIn = () => {
    if (!el) return;
    const target = opts.initialFocus?.() ?? focusableIn(el)[0] ?? el;
    target.focus();
  };

  const ref = (node: HTMLElement) => {
    el = node;
  };

  onMount(() => {
    register(entry);
    // Inside a Portal the node may not be attached yet when onMount fires.
    if (el?.isConnected) focusIn();
    else queueMicrotask(focusIn);
  });

  onCleanup(() => {
    // Only the dialog that has the keyboard hands focus back. One removed
    // from under another leaves focus in the dialog still open above it.
    const top = openDialogs[openDialogs.length - 1] === entry;
    unregister(entry);
    if (!top) {
      // If it held focus, the dialog still open gets it. A window in a Portal
      // is already detached here, so its lost focus shows as the page itself.
      const active = document.activeElement;
      if (!active || active === document.body || el?.contains(active)) {
        openDialogs[openDialogs.length - 1]?.el()?.focus();
      }
      return;
    }
    // A dialog still open keeps the keyboard: focus goes to the opener only
    // when the opener is inside it, never to something behind it.
    const below = openDialogs[openDialogs.length - 1]?.el();
    const reachable = (node: Element) => !below || below.contains(node);
    if (opener?.isConnected && !opener.closest("[inert]") && reachable(opener)) {
      opener.focus();
      return;
    }
    // The opener is gone, hidden or behind (a drawer that closed, a menu
    // item): keep focus out of nowhere (UX2 K11). Go to the dialog below,
    // else the page.
    const active = document.activeElement;
    if (active && active !== document.body && !el?.contains(active) && reachable(active)) return;
    const fallback = below ?? document.getElementById("main-content");
    fallback?.focus();
  });

  return {
    ref,
    titleId,
    dialogProps: {
      role: "dialog",
      "aria-modal": "true",
      "aria-labelledby": titleId,
      tabIndex: -1,
    },
  };
}

/**
 * True when an Escape keydown belongs to an open dialog, context menu or
 * search overlay, so page-level Escape shortcuts must leave it alone.
 */
export function isEscapeForOverlay(e: KeyboardEvent): boolean {
  if (e.defaultPrevented) return true;
  const target = e.target instanceof Element ? e.target : null;
  if (target?.closest("[role='dialog'], [data-context-menu], [data-search-overlay]")) {
    return true;
  }
  return document.querySelector("[role='dialog'], [data-context-menu], [data-search-overlay]") !== null;
}
