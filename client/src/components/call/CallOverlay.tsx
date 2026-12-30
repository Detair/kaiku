/**
 * CallOverlay Component
 *
 * The current direct call, floating over the app while its conversation is
 * not on screen: an incoming call can be answered from anywhere, and a
 * running one can be muted or left without finding the conversation first.
 */

import { Component, Show } from "solid-js";
import { Portal } from "solid-js/web";
import { useLocation, useNavigate } from "@solidjs/router";
import { MessageSquare } from "lucide-solid";
import CallBanner from "./CallBanner";
import { MODAL_LAYER } from "@/lib/a11y/modalLayer";
import { callState } from "@/stores/call";
import { selectDM } from "@/stores/dms";
import { guildsState, selectHome } from "@/stores/guilds";
import { t } from "@/i18n";

const CallOverlay: Component = () => {
  const navigate = useNavigate();
  const location = useLocation();
  const channelId = () => {
    const call = callState.currentCall;
    return call.status === "idle" ? null : call.channelId;
  };

  const openConversation = (id: string) => {
    if (guildsState.activeGuildId !== null) void selectHome();
    selectDM(id);
    // Admin and settings pages are routes of their own.
    if (location.pathname !== "/") navigate("/");
  };

  return (
    <Show when={channelId()}>
      {(id) => (
        <Portal>
          <section
            class="fixed top-4 right-4 w-80 max-w-[calc(100vw-2rem)] rounded-xl overflow-hidden border border-white/10 bg-surface-layer2 shadow-xl"
            style={{ "z-index": MODAL_LAYER.notice }}
            aria-label={t("voice.call.overlay")}
            data-testid="call-overlay"
            data-beside-dialog
          >
            <CallBanner channelId={id()} />
            <button
              type="button"
              onClick={() => openConversation(id())}
              class="w-full px-4 py-2 flex items-center gap-2 text-sm text-text-primary hover:bg-white/5 transition-colors"
            >
              <MessageSquare class="w-4 h-4" aria-hidden="true" />
              {t("voice.call.openConversation")}
            </button>
          </section>
        </Portal>
      )}
    </Show>
  );
};

export default CallOverlay;
