/**
 * ServerRail - Leftmost Vertical Navigation
 *
 * Discord-inspired server switcher with enhanced animations.
 *
 * Visual Behavior:
 * - Default: Circular avatars (rounded-full), opacity-80
 * - Hover: Transition to rounded-[16px], opacity-100
 * - Active: rounded-[16px] + white "pill" indicator on left
 *
 * Structure:
 * - Top: "Kaiku Home" logo (Unified Home dashboard)
 * - Middle: Server/Guild icons (scrollable)
 * - Bottom: "Create Server" (+) button, "Join Server" button
 */

import { Component, createSignal, For, Show, lazy, Suspense, onMount } from "solid-js";
import { serverPicture } from "@/lib/serverPicture";
import { t, plural } from "@/i18n";
import { Home, Plus, UserPlus, Compass } from "lucide-solid";
import {
  guildsState,
  selectHome,
  selectGuild,
  getGuildUnreadCount,
  selectDiscovery,
  isDiscoveryActive,
  loadGuilds,
} from "@/stores/guilds";
import { ModalFallback, LazyErrorBoundary } from "@/components/ui/LazyFallback";
import { isGuildDiscoveryOff } from "@/stores/serverFeatures";
import { bindDMsToAccount, loadDMs, getTotalUnreadCount } from "@/stores/dms";
import {
  bindFriendsToAccount,
  getIncomingRequestCount,
  loadPendingRequests,
} from "@/stores/friends";
import { authState } from "@/stores/auth";

// The signed-in user object the rail last loaded for (R2).
let lastSignIn: unknown = null;

const CreateGuildModal = lazy(
  () => import("@/components/guilds/CreateGuildModal"),
);
const JoinGuildModal = lazy(() => import("@/components/guilds/JoinGuildModal"));

interface ServerRailProps {
  compact?: boolean;
}

const ServerRail: Component<ServerRailProps> = (props) => {
  // Hover state (still local to component)
  const [hoveredServerId, setHoveredServerId] = createSignal<string | null>(
    null,
  );
  const [showCreateModal, setShowCreateModal] = createSignal(false);
  const [showJoinModal, setShowJoinModal] = createSignal(false);

  // Active server comes from guild store
  const isActive = (id: string) => {
    if (id === "home") return guildsState.activeGuildId === null;
    return guildsState.activeGuildId === id;
  };

  const isHovered = (id: string) => hoveredServerId() === id;

  /**
   * Calculate border radius based on hover/active state
   */
  const getBorderRadius = (id: string) => {
    return isActive(id) || isHovered(id) ? "16px" : "50%";
  };

  // Home counts unread direct messages plus friend requests waiting for an
  // answer (NAV-4, NAV-5): the app lands in a server after sign-in, so this
  // is where a new private message must show.
  const homeCount = () => getTotalUnreadCount() + getIncomingRequestCount();

  const unreadCount = (id: string) =>
    id === "home" ? homeCount() : getGuildUnreadCount(id);

  /**
   * Pill indicator: tall when active, a short dot only when there is
   * something unread, hidden otherwise (LIVE-1: an always-on dot read as
   * "unread").
   */
  const getPillHeight = (id: string) => {
    if (isActive(id)) return "40px";
    return unreadCount(id) > 0 ? "8px" : "0px";
  };

  /** The pill sits on the rail's left edge (12px margin, 10px when compact). */
  const pillClass = () =>
    `absolute ${props.compact ? "-left-2.5" : "-left-3"} top-1/2 -translate-y-1/2 w-1 bg-white rounded-r-full transition-all duration-200`;

  const badgeText = (count: number) => (count > 99 ? "99+" : String(count));

  /** Accessible name: the place plus how much is unread (NAV-15, NAV-21). */
  const labelWithCount = (name: string, count: number) =>
    count > 0
      ? `${name}, ${plural(count, { one: "home.rail.unread.one", other: "home.rail.unread.other" })}`
      : name;

  /** Home says what its number is made of: messages and requests (K8). */
  const homeLabel = () => {
    const parts = [t("home.rail.home")];
    const messages = getTotalUnreadCount();
    const requests = getIncomingRequestCount();
    if (messages > 0) {
      parts.push(plural(messages, { one: "home.rail.unreadMessages.one", other: "home.rail.unreadMessages.other" }));
    }
    if (requests > 0) {
      parts.push(plural(requests, { one: "home.sidebar.requestCount.one", other: "home.sidebar.requestCount.other" }));
    }
    return parts.join(", ");
  };

  onMount(() => {
    // Desktop and phone layouts each mount their own rail, so this runs
    // again when the window crosses the phone width. Load once per sign-in:
    // a different account resets the stores (W3); a new sign-in of the same
    // account reloads (R2: requests and messages may have come in while
    // signed out). A sign-in sets a fresh user object, a resize does not.
    const user = authState.user;
    const newSignIn = user !== lastSignIn;
    lastSignIn = user;
    const userId = user?.id ?? null;
    const newDMAccount = bindDMsToAccount(userId);
    const newFriendsAccount = bindFriendsToAccount(userId);
    if (newDMAccount || newSignIn) void loadDMs();
    if (newFriendsAccount || newSignIn) void loadPendingRequests();
  });



  /** Icon button size classes based on compact prop */
  const iconSize = () => (props.compact ? "w-9 h-9" : "w-12 h-12");

  /** Separator width based on compact prop */
  const separatorClass = () =>
    props.compact
      ? "w-6 h-0.5 bg-white/10 rounded-full my-1"
      : "w-8 h-0.5 bg-white/10 rounded-full my-1";

  return (
    <nav
      aria-label={t("home.rail.label")}
      class={`${props.compact ? 'w-[56px]' : 'w-[72px]'} flex flex-col items-center py-3 gap-2 bg-surface-base border-r border-border-solid z-20`}
      data-testid="server-rail"
    >
      {/* Home Icon - Kaiku Logo */}
      <div class="relative">
        {/* Pill Indicator */}
        <div
          class={pillClass()}
          aria-hidden="true"
          style={{ height: getPillHeight("home") }}
        />

        {/* Icon Container */}
        <button
          class={`${iconSize()} flex items-center justify-center bg-surface-layer2 transition-all duration-200 cursor-pointer`}
          data-testid="home-button"
          style={{
            "border-radius": getBorderRadius("home"),
            opacity: isActive("home") || isHovered("home") ? 1 : 0.85,
          }}
          aria-current={isActive("home") ? "page" : undefined}
          onMouseEnter={() => setHoveredServerId("home")}
          onMouseLeave={() => setHoveredServerId(null)}
          onClick={() => selectHome()}
          title={t("home.rail.home")}
          aria-label={homeLabel()}
        >
          <Home class="w-6 h-6 text-accent-primary" aria-hidden="true" />
        </button>
        <Show when={homeCount() > 0}>
          <div
            data-testid="home-unread-badge"
            aria-hidden="true"
            class="absolute -bottom-0.5 -right-0.5 min-w-5 h-5 px-1 bg-accent-primary text-on-accent text-xs font-bold rounded-full flex items-center justify-center pointer-events-none"
          >
            {badgeText(homeCount())}
          </div>
        </Show>
      </div>

      {/* Separator */}
      <div class={separatorClass()} />

      {/* Server Icons - Scrollable List */}
      {/* Full rail width, so the pill at the rail's left edge is not clipped
          by the scroll box (LIVE-1) */}
      <div class="flex-1 w-full flex flex-col items-center gap-2 overflow-y-auto overflow-x-hidden scrollbar-none">
        <Show when={guildsState.isLoading && guildsState.guilds.length === 0}>
          <div
            data-testid="guilds-loading"
            class={`${iconSize()} rounded-full bg-surface-layer2 animate-pulse`}
            aria-label={t("common.loading")}
            role="status"
          />
        </Show>
        <For each={guildsState.guilds}>
          {(guild) => {
            // Compute initials from guild name (e.g., "Gaming Squad" -> "GS")
            const initials = guild.name
              .split(" ")
              .map((word) => word[0])
              .join("")
              .toUpperCase()
              .slice(0, 2);

            return (
              <div class="relative">
                {/* Pill Indicator */}
                <div
                  class={pillClass()}
          aria-hidden="true"
                  style={{ height: getPillHeight(guild.id) }}
                />

                {/* Server Icon */}
                <button
                  class={`${iconSize()} flex items-center justify-center bg-surface-layer2 transition-all duration-200 cursor-pointer overflow-hidden`}
                  data-testid="guild-button"
                  style={{
                    "border-radius": getBorderRadius(guild.id),
                    opacity:
                      isActive(guild.id) || isHovered(guild.id) ? 1 : 0.85,
                  }}
                  aria-current={isActive(guild.id) ? "page" : undefined}
                  onMouseEnter={() => setHoveredServerId(guild.id)}
                  onMouseLeave={() => setHoveredServerId(null)}
                  onClick={() => selectGuild(guild.id)}
                  title={guild.name}
                  aria-label={labelWithCount(guild.name, getGuildUnreadCount(guild.id))}
                >
                  {guild.icon_url ? (
                    <img
                      src={serverPicture(guild.icon_url)}
                      alt={""}
                      class="w-full h-full object-cover"
                    />
                  ) : (
                    <span class="text-sm font-semibold text-text-primary" aria-hidden="true">
                      {initials}
                    </span>
                  )}
                </button>

                {/* Unread badge */}
                <Show when={getGuildUnreadCount(guild.id) > 0}>
                  <div
                    aria-hidden="true"
                    class="absolute -bottom-0.5 -right-0.5 min-w-5 h-5 px-1 bg-accent-primary text-on-accent text-xs font-bold rounded-full flex items-center justify-center pointer-events-none"
                  >
                    {badgeText(getGuildUnreadCount(guild.id))}
                  </div>
                </Show>
              </div>
            );
          }}
        </For>

        {/* Guild load error */}
        <Show when={guildsState.error}>
          {/* NAV-24: say it in words, not just "!" */}
          <button
            data-testid="guilds-retry"
            class={`${iconSize()} h-auto py-1 flex flex-col items-center justify-center gap-0.5 bg-error-bg/20 rounded-xl cursor-pointer text-error-text hover:bg-error-bg/30 transition-colors`}
            title={t("home.rail.loadFailed")}
            aria-label={t("home.rail.loadFailed")}
            onClick={() => loadGuilds()}
          >
            <span aria-hidden="true" class="font-bold">!</span>
            <span aria-hidden="true" class="text-xs leading-tight">{t("common.retry")}</span>
          </button>
        </Show>
      </div>

      {/* Separator before action buttons */}
      <div class={separatorClass()} />

      {/* Explore / Discover Servers Button (hidden when the instance has the
          server browser turned off) */}
      <Show when={!isGuildDiscoveryOff()}>
      <div class="relative">
        {/* Pill Indicator */}
        <Show when={isDiscoveryActive()}>
          <div
            class={pillClass()}
          aria-hidden="true"
            style={{ height: "40px" }}
          />
        </Show>
        <button
          class={`${iconSize()} flex items-center justify-center bg-surface-layer2 hover:bg-accent-primary/20 transition-all duration-200 cursor-pointer group`}
          style={{
            "border-radius":
              isDiscoveryActive() || isHovered("discover") ? "16px" : "50%",
            opacity: isDiscoveryActive() || isHovered("discover") ? 1 : 0.8,
          }}
          onMouseEnter={() => setHoveredServerId("discover")}
          onMouseLeave={() => setHoveredServerId(null)}
          onClick={() => selectDiscovery()}
          aria-label={t("home.rail.explore")}
          title={t("home.rail.explore")}
        >
          <Compass class="w-5 h-5 text-accent-primary" />
        </button>
      </div>
      </Show>

      {/* Add Server Button */}
      <div class="relative">
        <button
          class={`${iconSize()} flex items-center justify-center bg-surface-layer2 hover:bg-accent-primary/20 transition-all duration-200 cursor-pointer group`}
          data-testid="create-server-button"
          style={{
            "border-radius": isHovered("add") ? "16px" : "50%",
            opacity: isHovered("add") ? 1 : 0.8,
          }}
          onMouseEnter={() => setHoveredServerId("add")}
          onMouseLeave={() => setHoveredServerId(null)}
          onClick={() => setShowCreateModal(true)}
          title={t("home.rail.create")}
        >
          <Plus class="w-6 h-6 text-accent-primary transition-transform duration-200 group-hover:rotate-90" />
        </button>
      </div>

      {/* Join Server Button */}
      <div class="relative">
        <button
          class={`${iconSize()} flex items-center justify-center bg-surface-layer2 hover:bg-accent-primary/20 transition-all duration-200 cursor-pointer group`}
          style={{
            "border-radius": isHovered("join") ? "16px" : "50%",
            opacity: isHovered("join") ? 1 : 0.8,
          }}
          onMouseEnter={() => setHoveredServerId("join")}
          onMouseLeave={() => setHoveredServerId(null)}
          onClick={() => setShowJoinModal(true)}
          title={t("home.rail.join")}
        >
          <UserPlus class="w-5 h-5 text-accent-primary" />
        </button>
      </div>

      {/* Create Guild Modal */}
      <Show when={showCreateModal()}>
        <LazyErrorBoundary name="CreateGuildModal">
          <Suspense fallback={<ModalFallback />}>
            <CreateGuildModal onClose={() => setShowCreateModal(false)} />
          </Suspense>
        </LazyErrorBoundary>
      </Show>

      {/* Join Guild Modal */}
      <Show when={showJoinModal()}>
        <LazyErrorBoundary name="JoinGuildModal">
          <Suspense fallback={<ModalFallback />}>
            <JoinGuildModal onClose={() => setShowJoinModal(false)} />
          </Suspense>
        </LazyErrorBoundary>
      </Show>
    </nav>
  );
};

export default ServerRail;
