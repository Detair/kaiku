/**
 * Whether the current direct call has to float over the app: it does while
 * its conversation, which carries the call banner itself, is not on screen.
 */

import { createSignal } from "solid-js";
import { callState } from "./call";

/** The conversation on screen, reported by the conversation view. */
const [shownConversation, setShownConversation] = createSignal<string | null>(null);

export { setShownConversation };

export function callNeedsOverlay(): boolean {
  const call = callState.currentCall;
  return "channelId" in call && call.channelId !== shownConversation();
}
