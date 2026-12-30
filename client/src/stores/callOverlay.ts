/**
 * Whether the current direct call has to float over the app: it does while
 * its conversation, which carries the call banner itself, is not on screen.
 * A ringing call also floats while a dialog covers that conversation.
 */

import { createSignal } from "solid-js";
import { dialogOpen } from "@/lib/a11y/dialog";
import { callState } from "./call";

/** The conversation on screen, reported by the conversation view. */
const [shownConversation, setShownConversation] = createSignal<string | null>(null);

export { setShownConversation };

export function callNeedsOverlay(): boolean {
  const call = callState.currentCall;
  // Checked by status: the store merges, so an idle call keeps old fields.
  if (call.status === "idle") return false;
  if (call.channelId !== shownConversation()) return true;
  return call.status === "incoming_ringing" && dialogOpen();
}
