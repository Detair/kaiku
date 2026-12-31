import { Component, createSignal, onCleanup, onMount, For, Show } from "solid-js";
import { codeIs, messageHasCode } from "@/lib/errorCode";
import { KeyRound, Unlink, Plus } from "lucide-solid";
import * as tauri from "@/lib/tauri";
import { HttpError } from "@/lib/tauri/common";
import { errorText, SSO_ERRORS } from "@/i18n/errors";
import { formatRelativeTimeShort } from "@/lib/utils";
import { watchPopup } from "@/lib/oidcPopup";
import { safeProviderUrl } from "@/lib/requestOidc";
import type { IdentityInfo, OidcProvider } from "@/lib/types";
import ElevateDialog from "@/components/admin/ElevateDialog";
import { StepUpCancelled, withStepUp } from "@/lib/stepUp";
import { isProbation } from "@/stores/auth";
import { ReadOnlyNote } from "./security/SectionCard";
import { securityErrorText } from "./security/securityErrors";
import { t } from "@/i18n";

/** Longest the browser link flow waits for the provider window. */
const LINK_TIMEOUT_MS = 120_000;

/** Counts browser link attempts, for a window name no earlier attempt used. */
let linkAttempt = 0;

/**
 * Lists the external (OIDC) identities linked to the account, and lets the user
 * link an additional provider or unlink an existing one.
 *
 * Linking uses the native command on desktop (Tauri) and a popup + postMessage
 * handshake in the browser — see `tauri.linkIdentity`. The provider's callback
 * brings only a one-time code; the identity is linked once this session has
 * redeemed it (`tauri.completeIdentityLink`).
 *
 * C27: an identity is a sign-in method, so linking needs the step-up grant
 * `identity.link` (spent when the link starts) and unlinking
 * `identity.unlink` for that identity. The grant comes first; the link then
 * starts from a "Link now" click, because the provider popup must open inside
 * a click.
 */
const LinkedAccountsSection: Component = () => {
  const [identities, setIdentities] = createSignal<IdentityInfo[]>([]);
  const [providers, setProviders] = createSignal<OidcProvider[]>([]);
  const [loading, setLoading] = createSignal(true);
  const [error, setError] = createSignal<string | null>(null);
  // Slug currently being linked (disables its button / shows progress).
  const [linking, setLinking] = createSignal<string | null>(null);
  // Provider to link once the admin has confirmed with the re-auth dialog.
  const [pendingLink, setPendingLink] = createSignal<OidcProvider | null>(null);
  // Confirmed (step-up, and for an admin elevation), waiting for the user to
  // start the link themselves (a popup must open from a click, not after a
  // long confirmation). `afterElevation`: a second ELEVATION_REQUIRED is an
  // error, not another round.
  const [readyLink, setReadyLink] = createSignal<{ provider: OidcProvider; afterElevation: boolean } | null>(null);

  const loadData = async () => {
    try {
      setError(null);
      const resp = await tauri.listIdentities();
      setIdentities(resp.identities);
      // Available providers come from the public server settings; ignore
      // failures here (linking just won't be offered).
      try {
        const settings = await tauri.fetchServerSettings(tauri.getServerUrl());
        setProviders(settings.oidc_enabled ? settings.oidc_providers : []);
      } catch {
        setProviders([]);
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err));
    } finally {
      setLoading(false);
    }
  };

  onMount(loadData);

  // Stops the running browser attempt (listener + timers); also on dispose, so a
  // stale timer can never touch a popup opened later.
  let stopActive: (() => void) | null = null;
  // Abandons an attempt whose authorize request is still pending (closes the
  // blank popup; the continuation then does nothing).
  let abandonPending: (() => void) | null = null;
  onCleanup(() => {
    abandonPending?.();
    stopActive?.();
  });

  // Providers not already linked to this account.
  const availableProviders = (): OidcProvider[] => {
    const linkedSlugs = new Set(identities().map((i) => i.provider_slug));
    return providers().filter((p) => !linkedSlugs.has(p.slug));
  };

  const handleUnlink = async (identity: IdentityInfo) => {
    const label = identity.provider_name || identity.provider_slug;
    if (
      !window.confirm(
        `Unlink ${label}? You will no longer be able to sign in with it.`,
      )
    ) {
      return;
    }
    try {
      setError(null);
      await withStepUp({ action: "identity.unlink", target: identity.id, targetLabel: label }, () =>
        tauri.unlinkIdentity(identity.id),
      );
      setIdentities((prev) => prev.filter((i) => i.id !== identity.id));
    } catch (err) {
      // Never the server's text (C16): the last-sign-in-method guard, a
      // missing full session or grant are worded (Fable m5, Argon 3 #3).
      setError(securityErrorText(err, "settings.linkedAccounts.error.unlinkFailed"));
    }
  };

  // Text for a failed link, from a callback code or a native error string.
  const linkErrorText = (code: string): string | null => {
    // The grant expired (300 s) or was spent: confirm again.
    if (messageHasCode(code, "STEP_UP_REQUIRED")) return t("passkeys.error.stepUpRequired");
    if (messageHasCode(code, "LINK_SESSION_INVALID")) return t("settings.linkedAccounts.error.sessionInvalid");
    if (messageHasCode(code, "ACCOUNT_BANNED")) return t("settings.linkedAccounts.error.banned");
    if (messageHasCode(code, "SERVICE_UNAVAILABLE"))
      return t("settings.linkedAccounts.error.serviceUnavailable");
    return null;
  };

  /** "Link <provider>": the `identity.link` step-up, then "Link now". */
  const confirmLink = async (provider: OidcProvider) => {
    setError(null);
    stopActive?.();
    try {
      if (tauri.isTauri()) {
        // Desktop: no popup gesture is needed, so the link starts inside the
        // step-up and gets its one retry on STEP_UP_REQUIRED (Argon 3 #1).
        await withStepUp({ action: "identity.link", target: "", targetLabel: provider.display_name }, () =>
          handleLink(provider, false, true),
        );
        return;
      }
      await withStepUp({ action: "identity.link", target: "", targetLabel: provider.display_name }, async () => {
        setReadyLink({ provider, afterElevation: false });
      });
    } catch (err) {
      if (err instanceof StepUpCancelled) return;
      setError(securityErrorText(err, "auth.sso.linkFailed"));
    }
  };

  // `afterElevation` is true for the one retry that follows an elevation; a
  // second "elevation required" then ends in an error instead of asking again.
  const handleLink = async (provider: OidcProvider, afterElevation = false, rethrowStepUp = false) => {
    setError(null);
    stopActive?.();

    // Browser: the popup must open inside the click, before any request, or the
    // browser may block it once the user activation has expired. It starts
    // blank and is pointed at the provider once the server answers. A unique
    // name per attempt keeps an older window from being reused.
    const popup = tauri.isTauri()
      ? null
      : window.open("about:blank", `oidc-link-${Date.now()}-${++linkAttempt}`, "width=600,height=700");
    if (!tauri.isTauri() && !popup) {
      setError(t("settings.linkedAccounts.error.popupBlocked"));
      return;
    }
    setLinking(provider.slug);
    let disposed = false;
    const abandon = () => {
      disposed = true;
      popup?.close();
    };
    abandonPending = abandon;
    const settled = () => {
      if (abandonPending === abandon) abandonPending = null;
    };

    const needElevation = () => {
      setLinking(null);
      if (afterElevation) {
        setError(t("settings.linkedAccounts.error.elevationStillRequired"));
      } else {
        setPendingLink(provider);
      }
    };

    try {
      let result: Awaited<ReturnType<typeof tauri.linkIdentity>>;
      try {
        result = await tauri.linkIdentity(provider.slug);
      } catch (err) {
        if (disposed) return;
        settled();
        popup?.close();
        if (tauri.isElevationRequiredError(err)) {
          needElevation();
          return;
        }
        throw err;
      }
      if (disposed) return;
      settled();

      if (result.mode === "tauri" || !popup) {
        // Native command resolved on success; refresh the list.
        popup?.close();
        await loadData();
        setLinking(null);
        return;
      }

      // Browser: point the popup at the provider and wait for the callback's postMessage.
      const expectedOrigin = new URL(tauri.getServerUrl()).origin;
      // The blank popup is same-origin: only a real provider page goes into it.
      const target = safeProviderUrl(result.authUrl, expectedOrigin);
      if (!target) {
        popup.close();
        setError(t("auth.sso.linkFailed"));
        setLinking(null);
        return;
      }
      popup.location.href = target;
      const linkFailed = (code: string) => {
        if (codeIs(code, "ELEVATION_REQUIRED")) {
          needElevation();
          return;
        }
        setError(linkErrorText(code) ?? errorText(new HttpError(400, code, code), "auth.sso.linkFailed", SSO_ERRORS.byCode));
        setLinking(null);
      };
      // The callback only proved the identity: this session links it now.
      const finishLink = async (linkCode: unknown) => {
        try {
          if (typeof linkCode !== "string" || !linkCode) throw new HttpError(400, "OIDC_LINK_INVALID", "OIDC_LINK_INVALID");
          await tauri.completeIdentityLink(linkCode);
        } catch (err) {
          if (err instanceof HttpError && err.code) {
            linkFailed(err.code);
          } else {
            setError(errorText(err, "auth.sso.linkFailed"));
            setLinking(null);
          }
          return;
        }
        await loadData();
        setLinking(null);
      };
      const stop = () => {
        stopWatching();
        clearTimeout(ceiling);
        if (stopActive === stop) stopActive = null;
      };
      const stopWatching = watchPopup({
        popup,
        expectedOrigin,
        onMessage: (message) => {
          const data = message as { type?: unknown; success?: unknown; link_code?: unknown; error_code?: unknown } | null;
          if (data?.type !== "oidc-link-callback") return;
          stop();
          popup.close();
          if (data.success) {
            void finishLink(data.link_code);
          } else {
            linkFailed(String(data.error_code ?? ""));
          }
        },
        // The popup was closed without completing.
        onClosedWithoutResult: () => {
          stop();
          setError(t("settings.linkedAccounts.error.cancelled"));
          setLinking(null);
        },
      });
      stopActive = stop;
      // ...or it never reports back.
      const ceiling = setTimeout(() => {
        stop();
        popup.close();
        setError(t("settings.linkedAccounts.error.timeout"));
        setLinking(null);
      }, LINK_TIMEOUT_MS);
    } catch (err) {
      popup?.close();
      if (err instanceof HttpError && codeIs(err.code, "STEP_UP_REQUIRED")) {
        setLinking(null);
        // Inside withStepUp (desktop): its retry gets a new grant.
        if (rethrowStepUp) throw err;
        setError(t("passkeys.error.stepUpRequired"));
        return;
      } else if (err instanceof HttpError && err.code && err.code in SSO_ERRORS.byCode) {
        // Desktop: a named SSO code (e.g. OIDC_CLIENT_OUTDATED) gets its message.
        setError(errorText(err, "auth.sso.linkFailed", SSO_ERRORS.byCode));
      } else {
        const text = err instanceof Error ? err.message : String(err);
        setError(linkErrorText(text) ?? text);
      }
      setLinking(null);
    }
  };

  return (
    <div class="space-y-3">
      <h4 class="text-sm font-semibold text-text-secondary uppercase tracking-wide">
        Linked Accounts
      </h4>

      <Show when={error()}>
        <div role="alert" class="text-sm text-status-danger p-3 rounded-xl bg-status-danger/10 border border-status-danger/20">
          {error()}
        </div>
      </Show>

      <Show when={loading()}>
        <div class="text-sm text-text-secondary py-4 text-center">
          Loading linked accounts...
        </div>
      </Show>

      <Show when={!loading()}>
        <Show
          when={identities().length > 0}
          fallback={
            <div class="text-sm text-text-secondary py-2">
              No external accounts are linked to your profile.
            </div>
          }
        >
          <div class="space-y-2">
            <For each={identities()}>
              {(identity) => (
                <div class="flex items-center gap-3 p-3 rounded-xl bg-surface-layer2 border border-white/5">
                  <div class="shrink-0 text-text-secondary">
                    <KeyRound size={20} />
                  </div>
                  <div class="flex-1 min-w-0">
                    <span class="text-sm font-medium text-text-primary truncate block">
                      {identity.provider_name || identity.provider_slug}
                    </span>
                    <div class="flex items-center gap-2 text-xs text-text-secondary mt-0.5">
                      <Show when={identity.email}>
                        <span class="truncate">{identity.email}</span>
                        <span class="opacity-40">&middot;</span>
                      </Show>
                      <span>
                        {identity.last_used_at
                          ? `last used ${formatRelativeTimeShort(identity.last_used_at)}`
                          : `linked ${formatRelativeTimeShort(identity.created_at)}`}
                      </span>
                    </div>
                    <Show when={identity.active === false}>
                      <p class="text-xs text-text-primary mt-1">{t("settings.linkedAccounts.inactive")}</p>
                    </Show>
                  </div>
                  <Show when={!isProbation()}>
                    <button
                      onClick={() => handleUnlink(identity)}
                      class="shrink-0 p-1.5 rounded-lg text-text-secondary hover:text-status-danger hover:bg-status-danger/10 transition-colors"
                      title={`Unlink ${identity.provider_name || identity.provider_slug}`}
                    >
                      <Unlink size={16} />
                    </button>
                  </Show>
                </div>
              )}
            </For>
          </div>
        </Show>

        {/* C27: linking and unlinking need a full session (Argon 3 #4). */}
        <Show when={isProbation()}>
          <ReadOnlyNote />
        </Show>
        <Show when={!isProbation() && availableProviders().length > 0}>
          <div class="flex flex-wrap gap-2 pt-1">
            <For each={availableProviders()}>
              {(provider) => (
                <button
                  onClick={() => void confirmLink(provider)}
                  disabled={linking() !== null}
                  class="flex items-center gap-1.5 px-3 py-1.5 rounded-lg text-sm bg-surface-layer2 hover:bg-surface-highlight border border-white/5 text-text-primary transition-colors state-disabled"
                >
                  <Plus size={14} />
                  {linking() === provider.slug
                    ? "Linking..."
                    : `Link ${provider.display_name}`}
                </button>
              )}
            </For>
          </div>
        </Show>
      </Show>
      <Show when={readyLink()}>
        {(ready) => (
          <div class="flex items-center gap-3 p-3 rounded-xl bg-surface-layer2 border border-white/5">
            <p class="flex-1 text-sm text-text-primary">
              {t("settings.linkedAccounts.confirmed", { provider: ready().provider.display_name })}
            </p>
            <button
              type="button"
              onClick={() => {
                const target = ready();
                setReadyLink(null);
                void handleLink(target.provider, target.afterElevation);
              }}
              class="px-3 py-1.5 rounded-lg text-sm bg-accent-primary text-on-accent hover:bg-accent-primary/90"
            >
              {t("settings.linkedAccounts.linkNow")}
            </button>
          </div>
        )}
      </Show>
      <Show when={pendingLink()}>
        <ElevateDialog
          onElevated={() => {
            const provider = pendingLink();
            setPendingLink(null);
            if (provider) setReadyLink({ provider, afterElevation: true });
          }}
          onClose={() => setPendingLink(null)}
        />
      </Show>
    </div>
  );
};

export default LinkedAccountsSection;
