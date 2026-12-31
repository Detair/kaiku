/**
 * SetupWizard Component
 *
 * First-time server setup wizard for administrators.
 * Shows a mandatory blocking modal that guides the first admin through
 * configuring the server name, registration policy, and legal URLs.
 *
 * This wizard only appears when:
 * - User is the first user (automatically granted admin)
 * - Server setup has not been completed
 * - setup_required flag is true in auth response
 */

import { Component, createSignal, createEffect, createUniqueId, Show } from "solid-js";
import { codeIs } from "@/lib/errorCode";
import { authState, clearSetupRequired } from "@/stores/auth";
import { AlertCircle, CheckCircle, Server } from "lucide-solid";
import { HttpError, httpRequest } from "@/lib/tauri/common";
import Modal from "@/components/ui/Modal";
import { t, type MessageKey } from "@/i18n";
import { errorText } from "@/i18n/errors";

/** Setup config (matches server API). */
interface SetupConfig {
  server_name: string;
  /** The server also stores `invite_only`, which lets nobody register: shown as `closed`. */
  registration_policy: string;
  terms_url?: string | null;
  privacy_url?: string | null;
}

const SETUP_ERRORS: Partial<Record<string, MessageKey>> = {
  FORBIDDEN: "admin.setupWizard.error.notAdmin",
  FULL_SESSION_REQUIRED: "admin.setupWizard.error.fullSession",
  VALIDATION_ERROR: "admin.setupWizard.error.invalid",
};

const inputClass =
  "w-full px-3 py-2 bg-surface-base rounded-lg text-text-primary border border-white/10 focus:border-accent-primary focus:outline-none transition-colors state-disabled";
const labelClass = "block text-sm font-medium text-text-secondary mb-2";

const SetupWizard: Component = () => {
  // Form state
  const [serverName, setServerName] = createSignal("");
  const [registrationPolicy, setRegistrationPolicy] = createSignal<"open" | "closed">("closed");
  const [termsUrl, setTermsUrl] = createSignal("");
  const [privacyUrl, setPrivacyUrl] = createSignal("");

  // UI state
  const [isLoading, setIsLoading] = createSignal(false);
  const [isLoadingConfig, setIsLoadingConfig] = createSignal(false);
  const [error, setError] = createSignal<string | null>(null);
  const [isConfigLoaded, setIsConfigLoaded] = createSignal(false);
  const id = createUniqueId();

  // Load config from server (async function called by effect)
  async function loadConfig() {
    if (!authState.setupRequired || isConfigLoaded()) return;

    setIsLoadingConfig(true);
    setError(null);

    try {
      const config = await httpRequest<SetupConfig>("GET", "/api/setup/config");
      setServerName(config.server_name);
      setRegistrationPolicy(config.registration_policy === "open" ? "open" : "closed");
      setTermsUrl(config.terms_url || "");
      setPrivacyUrl(config.privacy_url || "");
      setIsConfigLoaded(true);
    } catch (err) {
      console.error("[SetupWizard] Failed to load config:", err);
      setError(errorText(err, "admin.setupWizard.error.loadFailed"));
    } finally {
      setIsLoadingConfig(false);
    }
  }

  // Load current config when wizard opens
  createEffect(() => {
    if (!authState.setupRequired || isConfigLoaded()) return;
    void loadConfig();
  });

  const handleSubmit = async (e: Event) => {
    e.preventDefault();
    setError(null);
    setIsLoading(true);

    try {
      const config: SetupConfig = {
        server_name: serverName().trim(),
        registration_policy: registrationPolicy(),
      };

      // Add optional URLs only if provided
      if (termsUrl().trim()) {
        config.terms_url = termsUrl().trim();
      }
      if (privacyUrl().trim()) {
        config.privacy_url = privacyUrl().trim();
      }

      await httpRequest<void>("POST", "/api/setup/complete", config);

      // Update auth state to hide the wizard
      clearSetupRequired();

      console.log("[SetupWizard] Server setup completed successfully");
    } catch (err) {
      setIsLoading(false);
      if (err instanceof HttpError && codeIs(err.code, "SETUP_ALREADY_COMPLETE")) {
        // Another admin finished it meanwhile: nothing is left to do here.
        clearSetupRequired();
        return;
      }
      console.error("[SetupWizard] Setup failed:", err);
      setError(errorText(err, "admin.setupWizard.error.failed", SETUP_ERRORS));
    }
  };

  // Only show wizard if setup is required
  return (
    <Show when={authState.setupRequired}>
      {/* Setup must be finished: a modal dialog without a way to close it. */}
      <Modal
        onClose={() => {}}
        closeOnBackdrop={false}
        labelledBy="setup-wizard-title"
        backdropClass="fixed inset-0 bg-black/80 flex items-center justify-center p-4"
        class="bg-surface-layer2 rounded-xl p-6 w-[32rem] max-w-full max-h-[calc(100dvh-2rem)] overflow-y-auto shadow-2xl border border-white/10"
        testId="setup-wizard"
      >
          {/* Header */}
          <div class="flex items-center gap-3 mb-6">
            <div class="p-3 bg-accent-primary/20 rounded-lg">
              <Server class="w-6 h-6 text-accent-primary" />
            </div>
            <div>
              <h2 id="setup-wizard-title" class="text-xl font-bold text-text-primary">
                {t("admin.setupWizard.title")}
              </h2>
              <p class="text-sm text-text-muted">
                {t("admin.setupWizard.subtitle")}
              </p>
            </div>
          </div>

          {/* Info banner */}
          <div class="mb-6 px-4 py-3 bg-blue-500/10 border border-blue-500/30 rounded-lg">
            <p class="text-sm text-text-primary">
              {t("admin.setupWizard.adminNote")}
            </p>
          </div>

          {/* Loading state */}
          <Show when={isLoadingConfig()}>
            <div class="flex items-center justify-center p-8">
              <div class="animate-spin rounded-full h-12 w-12 border-b-2 border-accent-primary" />
            </div>
          </Show>

          {/* Error banner */}
          <Show when={error()}>
            <div
              role="alert"
              class="mb-4 flex items-start gap-3 px-4 py-3 rounded-lg"
              style={{"background-color":"var(--color-error-bg)","border":"1px solid var(--color-error-border)","color":"var(--color-error-text)"}}
            >
              <AlertCircle class="w-5 h-5 flex-shrink-0 mt-0.5" />
              <span class="text-sm">{error()}</span>
              <Show when={!isConfigLoaded() && !isLoadingConfig()}>
                <button type="button" class="ml-auto text-sm underline" onClick={() => void loadConfig()}>
                  {t("common.tryAgain")}
                </button>
              </Show>
            </div>
          </Show>

          {/* Setup form */}
          <form onSubmit={handleSubmit} class="space-y-4">
            {/* Server Name */}
            <div>
              <label for={`${id}-name`} class={labelClass}>
                {t("admin.setupWizard.serverName")} <span class="text-error-text">*</span>
              </label>
              <input
                id={`${id}-name`}
                type="text"
                data-testid="setup-server-name"
                value={serverName()}
                onInput={(e) => setServerName(e.currentTarget.value)}
                placeholder={t("admin.setupWizard.serverNamePlaceholder")}
                required
                maxLength={64}
                disabled={isLoading()}
                class={inputClass}
              />
              <p class="mt-1 text-xs text-text-muted">
                {t("admin.setupWizard.serverNameHint")}
              </p>
            </div>

            {/* Registration Policy */}
            <div>
              <label for={`${id}-policy`} class={labelClass}>
                {t("admin.setupWizard.policy")} <span class="text-error-text">*</span>
              </label>
              <select
                id={`${id}-policy`}
                value={registrationPolicy()}
                onChange={(e) =>
                  setRegistrationPolicy(e.currentTarget.value === "open" ? "open" : "closed")
                }
                disabled={isLoading()}
                class={inputClass}
              >
                <option value="closed">{t("admin.setupWizard.policyClosed")}</option>
                <option value="open">{t("admin.setupWizard.policyOpen")}</option>
              </select>
              <p class="mt-1 text-xs text-text-muted">
                {t("admin.setupWizard.policyHint")}
              </p>
            </div>

            {/* Terms of Service URL */}
            <div>
              <label for={`${id}-terms`} class={labelClass}>
                {t("admin.setupWizard.termsUrl")}
              </label>
              <input
                id={`${id}-terms`}
                type="url"
                value={termsUrl()}
                onInput={(e) => setTermsUrl(e.currentTarget.value)}
                placeholder={t("admin.setupWizard.termsUrlPlaceholder")}
                disabled={isLoading()}
                class={inputClass}
              />
              <p class="mt-1 text-xs text-text-muted">{t("admin.setupWizard.optional")}</p>
            </div>

            {/* Privacy Policy URL */}
            <div>
              <label for={`${id}-privacy`} class={labelClass}>
                {t("admin.setupWizard.privacyUrl")}
              </label>
              <input
                id={`${id}-privacy`}
                type="url"
                value={privacyUrl()}
                onInput={(e) => setPrivacyUrl(e.currentTarget.value)}
                placeholder={t("admin.setupWizard.privacyUrlPlaceholder")}
                disabled={isLoading()}
                class={inputClass}
              />
              <p class="mt-1 text-xs text-text-muted">{t("admin.setupWizard.optional")}</p>
            </div>

            {/* Submit button */}
            <div class="flex items-center justify-end gap-3 pt-4 border-t border-white/10">
              <button
                type="submit"
                data-testid="setup-complete"
                disabled={isLoading() || !serverName().trim()}
                class="flex items-center gap-2 px-6 py-2.5 bg-accent-primary hover:bg-primary-hover text-on-accent font-medium rounded-lg transition-colors state-disabled"
              >
                <Show
                  when={!isLoading()}
                  fallback={
                    <>
                      <div class="w-4 h-4 border-2 border-white/30 border-t-white rounded-full animate-spin" />
                      <span>{t("admin.setupWizard.submitting")}</span>
                    </>
                  }
                >
                  <CheckCircle class="w-4 h-4" />
                  <span>{t("admin.setupWizard.submit")}</span>
                </Show>
              </button>
            </div>
          </form>

          {/* Footer note */}
          <div class="mt-4 pt-4 border-t border-white/10">
            <p class="text-xs text-text-muted text-center">
              {t("admin.setupWizard.onceNote")}
            </p>
          </div>
      </Modal>
    </Show>
  );
};

export default SetupWizard;
