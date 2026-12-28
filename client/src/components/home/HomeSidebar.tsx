import {
  Component,
  For,
  Show,
  createMemo,
  createSignal,
  onMount,
} from "solid-js";
import { t, plural } from "@/i18n";
import { Users, Plus, ChevronDown, SquarePen } from "lucide-solid";
import { dmsState, loadDMs, selectFriendsTab } from "@/stores/dms";
import DMItem from "./DMItem";
import UserPanel from "@/components/layout/UserPanel";
import VoicePanel from "@/components/voice/VoicePanel";
import { getIncomingRequestCount } from "@/stores/friends";
import { voiceState } from "@/stores/voice";
import AddFriend from "@/components/social/AddFriend";
import LazyDialog from "@/components/ui/LazyDialog";
import { createVirtualizer } from "@/lib/virtualizer";
import flokiThinking from "@/assets/emotes/floki_emote_2.webp";
import { lazyWindow } from "@/lib/chunkLoadError";

// Open on demand: each loads with its first use, off the startup payload.
const NewMessageModal = lazyWindow(() => import("./NewMessageModal"));
const SearchPanel = lazyWindow(() => import("@/components/search/SearchPanel"));

const HomeSidebar: Component = () => {
  const [showNewMessage, setShowNewMessage] = createSignal(false);
  const [showAddFriendModal, setShowAddFriendModal] = createSignal(false);
  const [showDMSearch, setShowDMSearch] = createSignal(false);
  const [showDMs, setShowDMs] = createSignal(true);

  onMount(() => {
    loadDMs();
  });

  // Voice bar on Home for every voice channel that is not a direct call
  // (NAV-6). A direct call has its own banner, and the bar's hang-up would
  // end it only half (W1). No server lookup: a channel created during the
  // session is not in the channel→server map yet (N2). A reconnecting
  // session keeps its channel; a lost one keeps the bar for "Rejoin".
  const inServerVoice = () => {
    const id = voiceState.channelId ?? voiceState.lostChannelId;
    if (!id) return false;
    return !dmsState.dms.some((d) => d.id === id);
  };


  // Sort DMs by last_message timestamp (descending)
  const sortedDMs = createMemo(() => {
    return [...dmsState.dms].sort((a, b) => {
      const timeA = a.last_message?.created_at || a.created_at;
      const timeB = b.last_message?.created_at || b.created_at;
      return new Date(timeB).getTime() - new Date(timeA).getTime();
    });
  });

  let dmListRef: HTMLDivElement | undefined;

  const virtualizer = createVirtualizer({
    get count() {
      return sortedDMs().length;
    },
    getScrollElement: () => dmListRef ?? null,
    estimateSize: () => 56,
    overscan: 3,
  });

  return (
    <aside class="w-[240px] flex flex-col bg-surface-layer2 border-r border-white/10 h-full z-10">
      {/* Search Bar - Opens DM Search Panel */}
      <div class="px-3 py-2 mt-2">
        <button
          onClick={() => setShowDMSearch(true)}
          class="w-full px-3 py-2 rounded-xl text-sm text-text-muted text-left outline-none border border-white/5 truncate whitespace-nowrap"
          style={{"background-color":"var(--color-surface-base)"}}
        >
          {t("home.sidebar.findConversation")}
        </button>
      </div>

      {/* Separator */}
      <div class="mx-3 my-1 border-t border-white/10" />

      {/* Friends Tab */}
      <div class="relative group mx-2 mt-1 flex items-center gap-1">
        {/* Active Pill */}
        <div
          class="absolute -left-2 top-1/2 -translate-y-1/2 w-1 bg-white rounded-r-full transition-all duration-200"
          style={{ height: dmsState.isShowingFriends ? "20px" : "0px" }}
        />
        <button
          onClick={() => selectFriendsTab()}
          class="flex-1 flex items-center gap-3 px-3 py-2 rounded-lg transition-colors"
          classList={{
            "bg-white/10 text-text-primary": dmsState.isShowingFriends,
            "hover:bg-white/5 text-text-secondary hover:text-text-primary":
              !dmsState.isShowingFriends,
          }}
        >
          <Users class="w-5 h-5 transition-colors" aria-hidden="true" />
          <span class="font-medium flex-1 text-left">{t("home.sidebar.friends")}</span>
          <Show when={getIncomingRequestCount() > 0}>
            <span
              data-testid="friends-request-count"
              class="min-w-5 h-5 px-1.5 rounded-full bg-accent-primary text-on-accent text-xs font-bold flex items-center justify-center"
              aria-label={plural(getIncomingRequestCount(), {
                one: "home.sidebar.requestCount.one",
                other: "home.sidebar.requestCount.other",
              })}
            >
              {getIncomingRequestCount() > 99 ? "99+" : getIncomingRequestCount()}
            </span>
          </Show>
        </button>

        {/* Quick Add Friend Button */}
        <button
          onClick={(e) => {
            e.stopPropagation();
            setShowAddFriendModal(true);
          }}
          class="p-2 rounded-lg text-text-secondary hover:text-accent-success hover:bg-white/10 transition-colors"
          title={t("home.sidebar.addFriend")}
          aria-label={t("home.sidebar.addFriend")}
        >
          <Plus class="w-5 h-5" aria-hidden="true" />
        </button>
      </div>

      {/* New message: always visible and labelled (NAV-8), also for touch and keyboard */}
      <div class="mx-2 mt-1">
        <button
          data-testid="new-dm-button"
          onClick={() => setShowNewMessage(true)}
          class="w-full flex items-center gap-3 px-3 py-2 rounded-lg text-text-secondary hover:text-text-primary hover:bg-white/5 transition-colors"
        >
          <SquarePen class="w-5 h-5" aria-hidden="true" />
          <span class="font-medium">{t("dm.new.title")}</span>
        </button>
      </div>

      {/* Separator */}
      <div class="mx-3 my-2 border-t border-white/10" />

      {/* Direct Messages Header */}
      <div class="flex items-center justify-between px-3 py-1 group mb-1">
        <button
          onClick={() => setShowDMs(!showDMs())}
          aria-expanded={showDMs()}
          class="flex items-center gap-1.5 px-1 py-1 rounded hover:bg-white/5 transition-colors flex-1 text-left"
        >
          <ChevronDown
            class="w-3 h-3 text-text-secondary transition-transform duration-200"
            classList={{ "-rotate-90": !showDMs() }}
          />
          <span class="text-xs font-semibold text-text-secondary uppercase tracking-wide group-hover:text-text-primary transition-colors">
            {t("home.sidebar.directMessages")}
          </span>
        </button>

      </div>

      {/* DM List */}
      <div ref={dmListRef} class="flex-1 overflow-y-auto px-2 pb-2">
        <Show when={showDMs()}>
          <Show
            when={!dmsState.isLoading}
            fallback={
              <div class="flex items-center justify-center py-8">
                <span class="text-text-secondary text-sm">{t("common.loading")}</span>
              </div>
            }
          >
            <Show
              when={dmsState.dms.length > 0}
              fallback={
                <div class="text-center py-8 px-4">
                  <img src={flokiThinking} alt={""} class="w-12 h-12 mx-auto mb-2 object-contain" loading="lazy" />
                  <p class="text-text-secondary text-sm">
                    {t("home.sidebar.empty")}
                  </p>
                  <button
                    onClick={() => setShowNewMessage(true)}
                    class="mt-2 text-accent-primary text-sm hover:underline"
                  >
                    {t("home.sidebar.startConversation")}
                  </button>
                </div>
              }
            >
              <div
                style={{
                  height: `${virtualizer.getTotalSize()}px`,
                  position: "relative",
                }}
              >
                <For each={virtualizer.getVirtualItems()}>
                  {(virtualItem) => {
                    const dm = () => sortedDMs()[virtualItem.index];
                    return (
                      <div
                        data-index={virtualItem.index}
                        ref={(el) => {
                          el.setAttribute("data-index", String(virtualItem.index));
                          virtualizer.measureElement(el);
                        }}
                        style={{
                          position: "absolute",
                          top: `${virtualItem.start}px`,
                          width: "100%",
                        }}
                      >
                        <Show when={dm()}>
                          <DMItem dm={dm()!} />
                        </Show>
                      </div>
                    );
                  }}
                </For>
              </div>
            </Show>
          </Show>
        </Show>
      </div>

      {/* Voice Panel: a running voice session stays controllable on Home (NAV-6) */}
      <Show when={inServerVoice()}>
        <VoicePanel />
      </Show>

      {/* User Panel (Bottom) */}
      <UserPanel />

      {/* New Message Modal */}
      <Show when={showNewMessage()}>
        <LazyDialog name="NewMessageModal" onClose={() => setShowNewMessage(false)}>
          <NewMessageModal onClose={() => setShowNewMessage(false)} />
        </LazyDialog>
      </Show>

      {/* Add Friend Modal */}
      <Show when={showAddFriendModal()}>
        <AddFriend onClose={() => setShowAddFriendModal(false)} />
      </Show>

      {/* DM Search Panel */}
      <Show when={showDMSearch()}>
        <LazyDialog name="SearchPanel" onClose={() => setShowDMSearch(false)}>
          <SearchPanel mode="dm" onClose={() => setShowDMSearch(false)} />
        </LazyDialog>
      </Show>
    </aside>
  );
};

export default HomeSidebar;
