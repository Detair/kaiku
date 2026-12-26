import { Component, createSignal, createResource, Show, For, onCleanup } from "solid-js";
import { A, useNavigate, useSearchParams } from "@solidjs/router";
import { register, authState, beginSignInChoice, clearError } from "@/stores/auth";
import { cancelAttempt, fetchServerSettings, oidcAuthorize } from "@/lib/tauri";
import { decodeLoginStep, type LoginStep, type OidcProvider } from "@/lib/types";
import { applyLoginStep, setFlowServer } from "@/stores/loginFlow";
import { KeyRound, ShieldAlert } from "lucide-solid";
import { Github, Chrome } from "@/components/icons/BrandIcons";
import PasswordInput from "@/components/ui/PasswordInput";
import { getThemeImage } from "@/lib/themeImage";
import { t } from "@/i18n";
import { HttpError, isTauri } from "@/lib/tauri/common";
import { openBlankSsoPopup, reloadAfterSsoPopup, watchSsoPopup } from "@/lib/oidcPopup";
import { safeReturnUrl } from "@/lib/returnUrl";
import { errorText, SSO_ERRORS } from "@/i18n/errors";
import { REGISTER_ERRORS, REGISTER_STATUS_ERRORS } from "@/lib/authErrors";
import { resolveSignInServer } from "@/lib/signInServer";

/** Map icon_hint to a Lucide icon component. */
function providerIcon(hint: string | null) {
  switch (hint) {
    case "github":
      return Github;
    case "chrome":
    case "google":
      return Chrome;
    default:
      return KeyRound;
  }
}

const Register: Component = () => {
  document.title = `${t("auth.register.pageTitle")} | Kaiku`;
  onCleanup(() => { document.title = "Kaiku"; });
  const navigate = useNavigate();
  // SSO popup watcher: ends with the view so a late result cannot act on a dead page.
  let stopWatching: (() => void) | undefined;
  let ssoPopup: Window | null = null;
  // The popup closed without reporting back: offer a reload (see reloadAfterSsoPopup).
  const [popupClosed, setPopupClosed] = createSignal(false);
  let disposed = false;
  const dismissPopupClosed = () => {
    setPopupClosed(false);
    setOidcLoading(null);
  };
  /** The SSO flow of the current choice (desktop: cancels the Rust wait). */
  let oidcCtl: AbortController | undefined;
  onCleanup(() => {
    disposed = true;
    oidcCtl?.abort();
    stopWatching?.();
    ssoPopup?.close();
  });
  const [searchParams] = useSearchParams();
  /** The sign-in page keeps the return URL (an SSO sign-up confirms there). */
  const loginPath = () => {
    const back = safeReturnUrl(searchParams.returnUrl);
    return back ? `/login?returnUrl=${encodeURIComponent(back)}` : "/login";
  };
  // The server the sign-in page talks to (on the desktop also the native
  // override): the settings, the registration and the SSO start all go there.
  const [serverChoice] = createResource(() => resolveSignInServer());
  const serverUrl = () => serverChoice() ?? "";
  const [username, setUsername] = createSignal("");
  const [email, setEmail] = createSignal("");
  const [displayName, setDisplayName] = createSignal("");
  const [password, setPassword] = createSignal("");
  const [confirmPassword, setConfirmPassword] = createSignal("");
  const [setupCode, setSetupCode] = createSignal("");
  /** The server refused a registration for the missing setup code. */
  const [codeAsked, setCodeAsked] = createSignal(false);
  const [localError, setLocalError] = createSignal("");
  const [oidcLoading, setOidcLoading] = createSignal<string | null>(null);

  const [settings] = createResource(serverChoice, async (url) => {
    if (!url.trim()) return null;
    try {
      return await fetchServerSettings(url);
    } catch (err) {
      console.warn("[Register] Failed to fetch server settings:", err instanceof Error ? err.message : err);
      return null;
    }
  });

  const handleRegister = async (e: Event) => {
    e.preventDefault();
    setLocalError("");
    clearError();

    if (!username().trim()) {
      setLocalError(t("auth.register.usernameRequired"));
      return;
    }
    if (username().length < 3) {
      setLocalError(t("auth.register.usernameShort"));
      return;
    }
    if (username().length > 32) {
      setLocalError(t("auth.register.usernameLong"));
      return;
    }
    if (!/^[a-z0-9_]+$/.test(username())) {
      setLocalError(t("auth.register.usernameChars"));
      return;
    }
    if (!password()) {
      setLocalError(t("auth.register.passwordRequired"));
      return;
    }
    if (password().length < 8) {
      setLocalError(t("auth.register.passwordShort"));
      return;
    }
    if (password() !== confirmPassword()) {
      setLocalError(t("auth.register.mismatch"));
      return;
    }

    const code = needsSetupCode() ? setupCode().trim() : undefined;
    if (code === "") {
      setLocalError(t("auth.register.setupCodeNeeded"));
      return;
    }

    // Nothing goes out before the server is known, or without one.
    const server = serverUrl();
    if (!server) {
      setLocalError(t("auth.register.failed"));
      return;
    }

    // Registering is a choice too: a running SSO sign-up is stale now, and
    // this one is once the user picks SSO or leaves.
    const choice = beginSignInChoice();
    const stale = () => disposed || !choice.isCurrent();
    try {
      await register(
        server,
        username(),
        password(),
        email() || undefined,
        displayName() || undefined,
        code,
      );
      // The ticket waits in Rust or memory (30 min); a later sign-up replaces it.
      if (stale()) return;
      // F8: no session yet; bind a sign-in method within 30 minutes.
      const back = safeReturnUrl(searchParams.returnUrl);
      navigate(back ? `/register/bind?returnUrl=${encodeURIComponent(back)}` : "/register/bind", { replace: true });
    } catch (err) {
      if (stale()) return;
      const cause = err instanceof Error && err.cause !== undefined ? err.cause : err;
      if (cause instanceof HttpError && cause.code === "SETUP_CODE_REQUIRED") {
        setCodeAsked(true);
        // Nothing was entered yet, so "this code is wrong" would mislead.
        if (code === undefined) {
          setLocalError(t("auth.register.setupCodeNeeded"));
          return;
        }
      }
      if (!authState.error) {
        setLocalError(
          errorText(
            err,
            "auth.register.failed",
            REGISTER_ERRORS,
            REGISTER_STATUS_ERRORS,
          ),
        );
      }
    }
  };

  const handleOidcRegister = async (provider: OidcProvider) => {
    setLocalError("");
    clearError();

    // One choice at a time: the result of an SSO sign-up the user left
    // (another choice, or this page went away) is never applied, and its
    // attempt is cancelled.
    const server = serverUrl();
    if (!server) {
      setLocalError(t("auth.register.ssoFailed"));
      return;
    }
    const choice = beginSignInChoice();
    oidcCtl?.abort();
    const ctl = new AbortController();
    oidcCtl = ctl;
    choice.signal.addEventListener("abort", () => ctl.abort(), { once: true });
    const stale = () => disposed || ctl.signal.aborted || !choice.isCurrent();
    const dropStale = (attemptId: string) => {
      void cancelAttempt(attemptId).catch(() => undefined);
    };

    // Browser: open the popup inside the click, before any await, or popup
    // blockers reject it. It is pointed at the provider once the server answers.
    stopWatching?.();
    const popup = isTauri() ? null : openBlankSsoPopup("oidc-register");
    ssoPopup = popup;
    if (!isTauri() && !popup) {
      setLocalError(t("auth.register.popupBlocked"));
      return;
    }
    setOidcLoading(provider.slug);
    ctl.signal.addEventListener(
      "abort",
      () => {
        stopWatching?.();
        popup?.close();
        if (oidcLoading() === provider.slug) setOidcLoading(null);
      },
      { once: true },
    );

    try {
      const result = await oidcAuthorize(server, provider.slug, ctl.signal);

      if (result.mode === "tauri") {
        if (stale()) {
          dropStale(result.step.attempt.attempt_id);
          return;
        }
        // Tauri: the SSO sign-in is confirmed on the sign-in page (C27, F3).
        setFlowServer(server);
        applyLoginStep(result.step, "oidc", server, choice);
        setOidcLoading(null);
        navigate(loginPath(), { replace: true });
        return;
      }

      // The view went away while the server answered: start nothing.
      if (stale()) {
        popup?.close();
        return;
      }

      // Browser: send the popup to the provider and wait for its callback
      const expectedOrigin = new URL(server).origin;
      stopWatching = watchSsoPopup({
        popup: popup!,
        expectedOrigin,
        onResult: (data) => {
          // The callback carries the next sign-in step (C27), never a token.
          setOidcLoading(null);
          let step: LoginStep;
          try {
            step = decodeLoginStep(data);
          } catch (err) {
            setLocalError(errorText(err, "auth.register.ssoFailed", SSO_ERRORS.byCode));
            return;
          }
          if (stale()) {
            dropStale(step.attempt.attempt_id);
            return;
          }
          setFlowServer(server);
          applyLoginStep(step, "oidc", server, choice);
          navigate(loginPath(), { replace: true });
        },
        onClosedWithoutResult: () => {
          // Closed by the user, or the callback lost its opener (IdP with
          // COOP) after the sign-in already set the refresh cookie.
          if (!stale()) setPopupClosed(true);
        },
      });
      popup!.location.href = result.authUrl;
    } catch (err) {
      stopWatching?.();
      popup?.close();
      if (stale()) return;
      setLocalError(errorText(err, "auth.register.ssoFailed", SSO_ERRORS.byCode));
      setOidcLoading(null);
    }
  };

  /** The server has no account yet (its settings say so, or it refused a
   *  registration for the code, also when the settings could not be read):
   *  the first one needs the server setup code, whatever the policy and the
   *  local-accounts switch (and never comes from SSO). */
  const needsSetupCode = () => settings()?.setup_code_required === true || codeAsked();

  const isClosed = () => {
    const s = settings();
    return s?.registration_policy === "closed" && !needsSetupCode();
  };

  const showLocalRegister = () => {
    const s = settings();
    return (
      !s || needsSetupCode() || (s.auth_methods.local && s.registration_policy !== "closed")
    );
  };

  const showOidc = () => {
    const s = settings();
    return (
      s?.oidc_enabled &&
      s.oidc_providers.length > 0 &&
      s.registration_policy !== "closed" &&
      !needsSetupCode()
    );
  };

  const error = () => localError() || authState.error;

  return (
    <div class="flex items-center justify-center min-h-dvh overflow-y-auto bg-background-primary py-8">
      <div class="flex w-full max-w-4xl mx-4 bg-background-secondary rounded-lg shadow-lg overflow-hidden">
        <div class="hidden lg:flex w-1/2 items-start justify-center pt-16 p-8 bg-surface-base">
          <img src={getThemeImage("floki_auth_register.png")} alt={t("auth.register.illustrationAlt")} class="w-full max-w-xs object-contain" loading="eager" decoding="async" fetchpriority="high" />
        </div>
        <div class="w-full lg:w-1/2 p-8">
        <h1 class="text-2xl font-bold mb-2 text-center text-text-primary">
          {t("auth.register.heading")}
        </h1>
        <p class="text-text-secondary text-center mb-6">
          {t("auth.register.subtitle")}
        </p>

        {/* Registration closed message */}
        <Show when={isClosed()}>
          <div class="flex items-center gap-3 p-4 rounded-lg border border-white/10 bg-white/5 text-text-secondary">
            <ShieldAlert class="w-5 h-5 flex-shrink-0" />
            <div>
              <p class="font-medium text-text-primary">
                {t("auth.register.closedTitle")}
              </p>
              <p class="text-sm mt-1">
                {t("auth.register.closed")}
              </p>
            </div>
          </div>
        </Show>

        {/* SSO Buttons */}
        <Show when={showOidc()}>
          <div class="space-y-2 mb-4">
            <For each={settings()!.oidc_providers}>
              {(provider) => {
                const Icon = providerIcon(provider.icon_hint);
                return (
                  <button
                    type="button"
                    class="w-full flex items-center justify-center gap-3 px-4 py-2.5 rounded-lg border border-white/10 bg-white/5 hover:bg-white/10 text-text-primary text-sm font-medium transition-colors"
                    disabled={authState.isLoading || !!oidcLoading()}
                    onClick={() => handleOidcRegister(provider)}
                  >
                    <Show
                      when={oidcLoading() !== provider.slug}
                      fallback={
                        <span class="w-4 h-4 border-2 border-white/30 border-t-white rounded-full animate-spin" />
                      }
                    >
                      <Icon class="w-4 h-4" />
                    </Show>
                    {t("auth.register.signUpWith", { provider: provider.display_name })}
                  </button>
                );
              }}
            </For>
          </div>
            <Show when={popupClosed()}>
              <div class="mb-4 flex items-center justify-between gap-3 text-sm text-text-secondary" role="status">
                <span>{t("auth.register.popupClosed")}</span>
                <span class="flex shrink-0 gap-3">
                  <button type="button" class="underline" onClick={reloadAfterSsoPopup}>
                    {t("auth.register.reload")}
                  </button>
                  <button type="button" class="underline" onClick={dismissPopupClosed}>
                    {t("common.cancel")}
                  </button>
                </span>
              </div>
            </Show>

          <Show when={showLocalRegister()}>
            <div class="relative my-5">
              <div class="absolute inset-0 flex items-center">
                <div class="w-full border-t border-white/10" />
              </div>
              <div class="relative flex justify-center text-xs">
                <span class="bg-background-secondary px-3 text-text-muted">
                  {t("auth.register.or")}
                </span>
              </div>
            </div>
          </Show>
        </Show>

        {/* Local Registration Form */}
        <Show when={showLocalRegister()}>
          <form onSubmit={handleRegister} method="post" noValidate class="space-y-4">
            <Show when={needsSetupCode()}>
              <div>
                <label for="register-setup-code" class="block text-sm font-medium text-text-secondary mb-1">
                  {t("auth.register.setupCode")} <span class="text-error-text">*</span>
                </label>
                <input
                  id="register-setup-code"
                  type="text"
                  class="input-field font-mono"
                  name="setup-code"
                  autocomplete="off"
                  autocapitalize="characters"
                  spellcheck={false}
                  data-testid="register-setup-code"
                  aria-describedby="register-setup-code-hint"
                  value={setupCode()}
                  onInput={(e) => setSetupCode(e.currentTarget.value)}
                  disabled={authState.isLoading}
                  required
                />
                <p id="register-setup-code-hint" class="text-xs text-text-muted mt-1">
                  {t("auth.register.setupCodeHint")}
                </p>
              </div>
            </Show>

            <div>
              <label for="register-username" class="block text-sm font-medium text-text-secondary mb-1">
                {t("common.username")} <span class="text-error-text">*</span>
              </label>
              <input
                id="register-username"
                type="text"
                class="input-field"
                name="username"
                autocomplete="username"
                data-testid="register-username"
                placeholder={t("auth.register.usernamePlaceholder")}
                pattern="^[a-z0-9_]{3,32}$"
                minLength={3}
                maxLength={32}
                value={username()}
                onInput={(e) => setUsername(e.currentTarget.value)}
                disabled={authState.isLoading}
                required
              />
              <p class="text-xs text-text-muted mt-1">
                {t("auth.register.usernameHint")}
              </p>
            </div>

            <div>
              <label for="register-email" class="block text-sm font-medium text-text-secondary mb-1">
                {t("auth.register.email")} <span class="text-text-muted">{t("auth.register.optional")}</span>
              </label>
              <input
                id="register-email"
                type="email"
                class="input-field"
                name="email"
                autocomplete="email"
                placeholder={t("auth.register.emailPlaceholder")}
                value={email()}
                onInput={(e) => setEmail(e.currentTarget.value)}
                disabled={authState.isLoading}
              />
            </div>

            <div>
              <label for="register-display-name" class="block text-sm font-medium text-text-secondary mb-1">
                {t("auth.register.displayName")} <span class="text-text-muted">{t("auth.register.optional")}</span>
              </label>
              <input
                id="register-display-name"
                type="text"
                class="input-field"
                name="name"
                autocomplete="name"
                placeholder={t("auth.register.displayNamePlaceholder")}
                value={displayName()}
                onInput={(e) => setDisplayName(e.currentTarget.value)}
                disabled={authState.isLoading}
              />
            </div>

            <div>
              <label for="register-password" class="block text-sm font-medium text-text-secondary mb-1">
                {t("auth.register.password")} <span class="text-error-text">*</span>
              </label>
              <PasswordInput
                id="register-password"
                class="input-field"
                name="new-password"
                autocomplete="new-password"
                data-testid="register-password"
                placeholder={t("auth.register.passwordPlaceholder")}
                value={password()}
                onInput={(e) => setPassword(e.currentTarget.value)}
                disabled={authState.isLoading}
                required
              />
              <p class="text-xs text-text-muted mt-1">{t("auth.register.passwordHint")}</p>
            </div>

            <div>
              <label for="register-confirm-password" class="block text-sm font-medium text-text-secondary mb-1">
                {t("auth.register.confirmPassword")} <span class="text-error-text">*</span>
              </label>
              <PasswordInput
                id="register-confirm-password"
                class="input-field"
                name="confirm-password"
                autocomplete="new-password"
                data-testid="register-password-confirm"
                placeholder={t("auth.register.confirmPasswordPlaceholder")}
                value={confirmPassword()}
                onInput={(e) => setConfirmPassword(e.currentTarget.value)}
                disabled={authState.isLoading}
                required
              />
            </div>

            <Show when={error()}>
              <div
                role="alert"
                class="p-3 rounded-md text-sm"
                style={{"background-color":"var(--color-error-bg)","border":"1px solid var(--color-error-border)","color":"var(--color-error-text)"}}
              >
                {error()}
              </div>
            </Show>

            <p class="text-xs text-text-muted text-center">
              {t("auth.register.terms")}
            </p>

            <button
              type="submit"
              class="btn-primary w-full flex items-center justify-center gap-2"
              data-testid="register-submit"
              disabled={authState.isLoading}
            >
              <Show
                when={!authState.isLoading}
                fallback={
                  <>
                    <span class="w-4 h-4 border-2 border-white/30 border-t-white rounded-full animate-spin" />
                    {t("auth.register.submitting")}
                  </>
                }
              >
                {t("auth.register.submit")}
              </Show>
            </button>
          </form>
        </Show>

        {/* Error display when no local form */}
        <Show when={!showLocalRegister() && !isClosed() && error()}>
          <div
            role="alert"
            class="p-3 rounded-md text-sm"
            style={{"background-color":"var(--color-error-bg)","border":"1px solid var(--color-error-border)","color":"var(--color-error-text)"}}
          >
            {error()}
          </div>
        </Show>

        <p class="flex justify-center gap-1 text-sm text-text-secondary mt-4">
          <span>{t("auth.register.haveAccount")}</span>
          <A href="/login" class="text-primary auth-link">
            {t("common.login")}
          </A>
        </p>
        </div>
      </div>
    </div>
  );
};

export default Register;
