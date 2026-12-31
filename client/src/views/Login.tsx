import { Component, createEffect, createMemo, createSignal, createResource, lazy, Match, Show, Switch, For, on, onCleanup, onMount } from "solid-js";
import { A, useNavigate, useSearchParams } from "@solidjs/router";
import {
  authState,
  beginSignInChoice,
  clearError,
  currentSignInChoice,
  loginWithPasskey,
  type SignInChoice,
} from "@/stores/auth";
import { cancelAttempt, fetchServerSettings, getDefaultServerUrl, oidcAuthorize } from "@/lib/tauri";
import { pendingRegistration } from "@/lib/tauri/registration";
import { decodeLoginStep, type LoginStep, type OidcProvider } from "@/lib/types";
import { KeyRound, Smartphone } from "lucide-solid";
import { Github, Chrome } from "@/components/icons/BrandIcons";
import PasswordInput from "@/components/ui/PasswordInput";
import { getThemeImage } from "@/lib/themeImage";
import { t } from "@/i18n";
import { HttpError, isTauri } from "@/lib/tauri/common";
import { openBlankSsoPopup, watchSsoPopup } from "@/lib/oidcPopup";
import { safeReturnUrl } from "@/lib/returnUrl";
import { chooseServer, initialServer, setSignInServer } from "@/lib/signInServer";
import { errorText, SSO_ERRORS } from "@/i18n/errors";
import { formatPasskeyError, LOGIN_ERRORS, loginErrorText } from "@/lib/authErrors";
import PasskeyButton from "@/components/auth/PasskeyButton";
import LinuxPasskeyHint from "@/components/auth/LinuxPasskeyHint";
import { LazyErrorBoundary } from "@/components/ui/LazyFallback";
import { PasskeyError } from "@/lib/tauri/passkeys";
import { isConditionalMediationAvailable, isWebAuthnAvailable } from "@/lib/webauthn";
import {
  applyLoginStep,
  leaveFlow,
  loginFlow,
  loginFlowBusy,
  loginFlowError,
  retryLoginFlow,
  setFlowServer,
  startPhoneSignIn,
  submitPassword,
  submitTotp,
  usePhoneNotAtHand,
} from "@/stores/loginFlow";
// The sign-in steps after the form (QR, confirmation, TOTP, ended) are not
// on the startup path (bundle budget): the form preloads them. No Suspense
// around them, so the form's own resources (server settings, the QR image)
// never blank the page while they refetch.
const QrLoginPanel = lazy(() => import("@/components/auth/login/QrLoginPanel"));
const ConfirmationPanel = lazy(() => import("@/components/auth/login/ConfirmationPanel"));
const TotpStepPanel = lazy(() => import("@/components/auth/login/TotpStepPanel"));
const AttemptEnded = lazy(() => import("@/components/auth/login/AttemptEnded"));
/** Desktop only: which server to sign in to. */
const ServerChoice = lazy(() => import("@/components/auth/login/ServerChoice"));
const STEP_PANELS = [QrLoginPanel, ConfirmationPanel, TotpStepPanel, AttemptEnded];

/** A step panel whose chunk cannot load: say so, reload, or back to the form (Flash r3 p3 #2). */
const StepLoadFailed: Component = () => (
  <div role="alert" class="space-y-3">
    <p class="text-base text-text-primary">{t("common.loadFailed")}</p>
    <div class="flex flex-wrap gap-2">
      <button type="button" class="btn-primary min-h-11 px-4 text-base" onClick={() => window.location.reload()}>
        {t("common.reload")}
      </button>
      <button
        type="button"
        class="min-h-11 px-4 rounded-lg border border-white/15 text-base text-text-primary hover:bg-white/5"
        onClick={() => void leaveFlow()}
      >
        {t("auth.flow.back")}
      </button>
    </div>
  </div>
);

/** A conditional ceremony lives 300 s on the server; restart it before. */
const CONDITIONAL_RESTART_MS = 270_000;
/** Pause after a server change before autofill starts again. */
const SERVER_CHANGE_DEBOUNCE_MS = 500;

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

const Login: Component = () => {
  document.title = `${t("common.login")} | Kaiku`;
  onCleanup(() => { document.title = "Kaiku"; });
  const navigate = useNavigate();
  // SSO popup watcher: ends with the view so a late result cannot act on a dead page.
  let stopWatching: (() => void) | undefined;
  let ssoPopup: Window | null = null;
  // The provider whose popup closed without reporting back: offer another try.
  const [popupClosed, setPopupClosed] = createSignal<OidcProvider | null>(null);
  let disposed = false;
  onCleanup(() => {
    disposed = true;
    stopWatching?.();
    ssoPopup?.close();
    // SM1 "close the screen": a live attempt is cancelled.
    void leaveFlow();
  });
  const [searchParams] = useSearchParams();
  // In the browser the page's own server; the desktop app asks for one when
  // it knows none ("").
  const [serverUrl, setServerUrl] = createSignal(initialServer());
  const [changingServer, setChangingServer] = createSignal(false);
  // Native mode: a tester override (KAIKU_SERVER_URL) beats the server used last.
  // Until the app has answered, no server is published (the browser has no
  // override to wait for).
  const [overrideSettled, setOverrideSettled] = createSignal(!isTauri());
  onMount(async () => {
    try {
      const override = await getDefaultServerUrl();
      if (override) setServerUrl(override);
    } catch (err) {
      console.warn("[Login] Could not read default server URL:", err instanceof Error ? err.message : err);
    } finally {
      setOverrideSettled(true);
    }
  });
  // The pre-session pages (recover, secure my account) use this server on
  // a desktop start without a session (Codex review M3).
  createEffect(() => {
    if (overrideSettled()) setSignInServer(serverUrl());
  });
  const [username, setUsername] = createSignal("");
  /** The password comes last: passkey and phone are the usual ways in. */
  const [passwordShown, setPasswordShown] = createSignal(false);
  let passwordRow: HTMLDivElement | undefined;
  const [password, setPassword] = createSignal("");
  const [localError, setLocalError] = createSignal("");
  const [oidcLoading, setOidcLoading] = createSignal<string | null>(null);

  /** Desktop: ask for the server address instead of showing the form. */
  const askServer = () => isTauri() && overrideSettled() && (changingServer() || !serverUrl());
  const hostOf = (url: string) => {
    try {
      return new URL(url).host;
    } catch {
      return url;
    }
  };
  const serverHost = () => hostOf(serverUrl());
  // Desktop: the app was closed between registering and choosing a way to
  // sign in. (In a browser the page's own address leads back there.)
  const [unfinishedRegistration, setUnfinishedRegistration] = createSignal<string | null>(null);
  onMount(async () => {
    try {
      setUnfinishedRegistration(await pendingRegistration());
    } catch (err) {
      console.warn("[Login] Could not look for an unfinished registration:", err instanceof Error ? err.message : err);
    }
  });
  const useServer = (url: string) => {
    setLocalError("");
    clearError();
    if (url !== serverUrl()) {
      // What was typed belongs to the other server: it must not be sent here.
      setUsername("");
      setPassword("");
      setPasswordShown(false);
    }
    chooseServer(url);
    setServerUrl(url);
    setChangingServer(false);
  };

  const [settings] = createResource(serverUrl, async (url) => {
    if (!url.trim()) return null;
    try {
      return await fetchServerSettings(url);
    } catch (err) {
      console.warn("[Login] Failed to fetch server settings:", err instanceof Error ? err.message : err);
      return null;
    }
  });

  // A sign-in step produced the session: continue where the user came from.
  createEffect(() => {
    if (authState.user) {
      navigate(safeReturnUrl(searchParams.returnUrl) ?? "/", { replace: true });
    }
  });

  // Passkeys (F1, C29): autofill (conditional mediation) runs in the
  // background in browsers; the button runs a modal ceremony (desktop: the
  // system browser).
  const desktop = isTauri();
  const showPasskey = () => desktop || isWebAuthnAvailable();
  const [passkeyBusy, setPasskeyBusy] = createSignal(false);
  let conditionalCtl: AbortController | undefined;
  let modalCtl: AbortController | undefined;
  let restartTimer: ReturnType<typeof setTimeout> | undefined;
  /** A pending autofill start after a server change. */
  let serverChangeTimer: ReturnType<typeof setTimeout> | undefined;

  /**
   * The last sign-in choice this page began that is not autofill (the
   * button, password, phone, SSO). While it is current it is in flight: every
   * way it ends without a session starts autofill, which begins a newer one.
   */
  let explicitChoice: SignInChoice | null = null;
  const explicitInFlight = () => explicitChoice?.isCurrent() === true;

  // Bumped by every start and stop: a start still waiting for
  // `isConditionalMediationAvailable` gives way to anything later (Argon B R2).
  let conditionalGeneration = 0;
  const stopConditional = () => {
    conditionalGeneration += 1;
    conditionalCtl?.abort();
    conditionalCtl = undefined;
    clearTimeout(restartTimer);
    clearTimeout(serverChangeTimer);
  };

  /** Words a passkey failure; silent for cancels and aborts. */
  const showPasskeyError = (err: unknown) => {
    if (!(err instanceof PasskeyError)) {
      setLocalError(errorText(err, "passkeys.error.failed", LOGIN_ERRORS));
      return;
    }
    // PASSKEY_UNKNOWN was already signalled; PASSKEY_PENDING never is (B.1).
    const text = formatPasskeyError(err);
    if (text) setLocalError(text);
  };

  const afterPasskey = () =>
    navigate(safeReturnUrl(searchParams.returnUrl) ?? "/", { replace: true });

  // After a failed autofill (cancelled sheet, server error) it restarts,
  // with a growing pause so an offline server is not hammered.
  const FIRST_BACKOFF_MS = 2_000;
  let conditionalBackoff = FIRST_BACKOFF_MS;
  const startConditional = async () => {
    // Never beside the button's ceremony (it restarts autofill when done),
    // and only while the form (with its user-name field) is shown.
    if (desktop || disposed || modalCtl || !onForm() || !isWebAuthnAvailable()) return;
    const generation = ++conditionalGeneration;
    const available = await isConditionalMediationAvailable();
    if (!available || disposed || generation !== conditionalGeneration) return;
    stopConditional();
    const ctl = new AbortController();
    conditionalCtl = ctl;
    restartTimer = setTimeout(() => {
      if (conditionalCtl === ctl) void startConditional();
    }, CONDITIONAL_RESTART_MS);
    try {
      await loginWithPasskey(serverUrl(), {
        mediation: "conditional",
        signal: ctl.signal,
        // The name typed by the time a passkey is picked.
        username: () => username().trim() || undefined,
      });
      afterPasskey();
    } catch (err) {
      if (ctl.signal.aborted || conditionalCtl !== ctl) return;
      // Autofill stays quiet, except for a removed or a pending passkey.
      if (err instanceof PasskeyError && ["PASSKEY_UNKNOWN", "PASSKEY_PENDING"].includes(err.code)) {
        showPasskeyError(err);
      }
      clearTimeout(restartTimer);
      const delay = conditionalBackoff;
      conditionalBackoff = Math.min(conditionalBackoff * 2, 60_000);
      restartTimer = setTimeout(() => {
        if (conditionalCtl === ctl) void startConditional();
      }, delay);
    }
  };
  // A changed server gets its own autofill ceremony: the old one stops at
  // once, the new one starts after a pause (no ceremony per keystroke) and
  // with the first backoff again. The button's ceremony restarts autofill
  // itself when it ends.
  createEffect(
    on(
      serverUrl,
      () => {
        // Not beside another choice: autofill would begin a newer one and
        // end it (an SSO popup closes; Fable r2 follow-up a).
        if (modalCtl || explicitInFlight()) return;
        stopConditional();
        conditionalBackoff = FIRST_BACKOFF_MS;
        serverChangeTimer = setTimeout(() => {
          if (!explicitInFlight()) void startConditional();
        }, SERVER_CHANGE_DEBOUNCE_MS);
      },
      { defer: true },
    ),
  );
  onMount(() => {
    void startConditional();
    // Fetch the step panels' chunks now, so a step shows without a wait.
    for (const panel of STEP_PANELS) void panel.preload().catch(() => {});
  });
  onCleanup(() => {
    stopConditional();
    modalCtl?.abort();
    oidcCtl?.abort();
  });

  const handlePasskey = async () => {
    setPassword(""); // Another way was chosen: what was typed has no use.
    setLocalError("");
    clearError();
    stopConditional();
    modalCtl?.abort();
    const ctl = new AbortController();
    modalCtl = ctl;
    setPasskeyBusy(true);
    // A new sign-in choice (begun by loginWithPasskey before it awaits): an
    // SSO wait, a password or phone attempt in flight are stale now (Codex
    // review M1).
    const signingIn = loginWithPasskey(serverUrl(), {
      mediation: "optional",
      signal: ctl.signal,
      username: username().trim() || undefined,
    });
    const choice = currentSignInChoice();
    explicitChoice = choice;
    try {
      await signingIn;
      afterPasskey();
    } catch (err) {
      if (!ctl.signal.aborted) showPasskeyError(err);
    } finally {
      if (modalCtl === ctl) {
        modalCtl = undefined;
        setPasskeyBusy(false);
        // Autofill comes back only for this choice: a newer one (SSO) that
        // aborted the ceremony keeps the page to itself (Codex r3).
        if (!disposed && choice?.isCurrent()) void startConditional();
      }
    }
  };

  const cancelPasskey = () => {
    modalCtl?.abort();
    modalCtl = undefined;
    setPasskeyBusy(false);
  };

  /** "Use a passkey instead" on the QR: back to the form, then the button's ceremony. */
  const usePasskeyInstead = () => {
    void leaveFlow();
    void handlePasskey();
  };

  // Autofill belongs to the form: it stops while a sign-in step (QR,
  // confirmation, TOTP) replaces the form and starts again when the form
  // comes back.
  const onForm = createMemo(() => loginFlow().step === "form");
  createEffect(
    on(
      onForm,
      (shown) => {
        if (!shown) stopConditional();
        else if (!disposed) void startConditional();
      },
      { defer: true },
    ),
  );

  const showPassword = () => {
    setPasswordShown(true);
    passwordRow?.querySelector("input")?.focus();
  };

  const handleLogin = async (e: Event) => {
    e.preventDefault();
    setLocalError("");
    clearError();

    // Enter in the user name field, with the password still folded away.
    if (!passwordShown()) {
      showPassword();
      return;
    }
    if (!username().trim()) {
      setLocalError(t("auth.login.usernameRequired"));
      return;
    }
    if (!password()) {
      setLocalError(t("auth.login.passwordRequired"));
      return;
    }

    stopConditional();
    // Never a session: the answer is the confirmation QR or the TOTP step.
    const submitting = submitPassword(serverUrl(), username(), password());
    const choice = currentSignInChoice();
    explicitChoice = choice;
    try {
      await submitting;
      setPassword("");
    } catch (err) {
      if (!authState.error) setLocalError(loginErrorText(err));
      // The form stays: so does passkey autofill, unless another choice runs.
      if (!disposed && choice?.isCurrent()) void startConditional();
    }
  };

  const handlePhoneSignIn = async () => {
    setPassword("");
    setLocalError("");
    clearError();
    stopConditional();
    const starting = startPhoneSignIn(serverUrl());
    const choice = currentSignInChoice();
    explicitChoice = choice;
    await starting;
    // A start that failed stays on the form: autofill comes back (Fable R4;
    // startConditional itself runs only while the form is shown).
    if (!disposed && choice?.isCurrent()) void startConditional();
  };

  const handleTotp = (code: string) => {
    submitTotp(code).catch(() => {
      // The store keeps the step and words the failure (loginFlowError).
    });
  };

  /** The SSO flow of the current choice (desktop: cancels the Rust wait). */
  let oidcCtl: AbortController | undefined;

  const handleOidcLogin = async (provider: OidcProvider) => {
    setPassword("");
    setLocalError("");
    setPopupClosed(null);
    clearError();
    stopConditional();
    // One choice at a time (Codex review M1): this SSO sign-in makes every
    // other one stale, and it is stale itself once another starts. Its
    // server is the one chosen now, not when the answer arrives.
    const choice = beginSignInChoice();
    explicitChoice = choice;
    const server = serverUrl();
    oidcCtl?.abort();
    const ctl = new AbortController();
    oidcCtl = ctl;
    const stale = () => disposed || ctl.signal.aborted || !choice.isCurrent();
    choice.signal.addEventListener("abort", () => ctl.abort(), { once: true });

    // Browser: open the popup inside the click, before any await, or popup
    // blockers reject it. It is pointed at the provider once the server answers.
    stopWatching?.();
    const popup = isTauri() ? null : openBlankSsoPopup("oidc-login");
    ssoPopup = popup;
    if (!isTauri() && !popup) {
      setLocalError(t("auth.login.popupBlocked"));
      void startConditional();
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

    /** A step that arrived for a choice the user left: its attempt goes. */
    const dropStale = (attemptId: string) => {
      void cancelAttempt(attemptId).catch(() => undefined);
    };

    try {
      const result = await oidcAuthorize(server, provider.slug, ctl.signal);

      if (result.mode === "tauri") {
        // Tauri: Rust redeemed the hand-off code; the PC confirms next (F3).
        if (stale()) {
          dropStale(result.step.attempt.attempt_id);
          return;
        }
        setOidcLoading(null);
        setFlowServer(server);
        applyLoginStep(result.step, "oidc", server, choice);
        return;
      }

      // The view went away, or another sign-in was chosen: start nothing.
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
          // The callback carries the next step (C27), never a token.
          setOidcLoading(null);
          let step: LoginStep;
          try {
            step = decodeLoginStep(data);
          } catch (err) {
            setLocalError(errorText(err, "auth.login.ssoFailed", SSO_ERRORS.byCode));
            return;
          }
          if (stale()) {
            dropStale(step.attempt.attempt_id);
            return;
          }
          setFlowServer(server);
          applyLoginStep(step, "oidc", server, choice);
        },
        onError: (code) => {
          // The form says why (the popup shows only a general sentence).
          popup?.close();
          if (stale()) return;
          setOidcLoading(null);
          setLocalError(errorText(new HttpError(400, code, code), "auth.login.ssoFailed", SSO_ERRORS.byCode));
          void startConditional();
        },
        onClosedWithoutResult: () => {
          // Closed by the user, or the callback page lost its opener (a
          // provider with COOP): nobody is signed in, this attempt is over.
          if (stale()) return;
          setOidcLoading(null);
          setPopupClosed(provider);
          void startConditional();
        },
      });
      popup!.location.href = result.authUrl;
    } catch (err) {
      stopWatching?.();
      popup?.close();
      if (stale()) return;
      setLocalError(errorText(err, "auth.login.ssoFailed", SSO_ERRORS.byCode));
      setOidcLoading(null);
      // The SSO start failed and the form stays: autofill comes back (Fable R4).
      void startConditional();
    }
  };

  const showLocalLogin = () => {
    const s = settings();
    // Show local login if settings haven't loaded yet, or if local auth is enabled
    return !s || s.auth_methods.local;
  };

  const showOidc = () => {
    const s = settings();
    return s?.oidc_enabled && s.oidc_providers.length > 0;
  };

  // Offer registration only when the server says it is open (or needs its first
  // account). The server takes no registration under any other policy.
  const inviteReturnUrl = () => {
    const url = safeReturnUrl(searchParams.returnUrl);
    return url && /^\/invite\/[A-Za-z0-9]+/.test(url) ? url : null;
  };
  const showRegisterLink = () => {
    // A server without accounts: its first account is made with the setup code.
    if (settings()?.setup_code_required === true) return true;
    return settings()?.registration_policy === "open";
  };

  const error = () => localError() || authState.error || loginFlowError();

  return (
    <div class="flex items-center justify-center min-h-dvh overflow-y-auto bg-background-primary">
      <div class="flex w-full max-w-4xl mx-4 bg-background-secondary rounded-lg shadow-lg overflow-hidden">
        {/* Left: Floki illustration */}
        <div class="hidden lg:flex w-1/2 items-center justify-center p-8 bg-surface-base">
          <img src={getThemeImage("floki_auth_welcome.png")} alt={t("auth.login.illustrationAlt")} class="w-full max-w-xs object-contain" loading="eager" decoding="async" fetchpriority="high" />
        </div>
        {/* Right: Form */}
        <div class="w-full lg:w-1/2 p-8">
        <h1 class="text-2xl font-bold mb-2 text-center text-text-primary">
          {t("auth.login.heading")}
        </h1>
        <p class="text-text-secondary text-center mb-6">
          {t("auth.login.subtitle")}
        </p>

        <Switch>
          <Match when={(() => { const f = loginFlow(); return f.step === "qr" ? f : null; })()}>
            {(f) => (
              <LazyErrorBoundary name="QrLoginPanel" fallback={<StepLoadFailed />}>
                <QrLoginPanel
                  attempt={f().attempt}
                  payload={f().qrPayload}
                  onBack={() => void leaveFlow()}
                  onUsePasskey={showPasskey() ? usePasskeyInstead : undefined}
                />
              </LazyErrorBoundary>
            )}
          </Match>
          <Match when={(() => { const f = loginFlow(); return f.step === "confirm" ? f : null; })()}>
            {(f) => (
              <LazyErrorBoundary name="ConfirmationPanel" fallback={<StepLoadFailed />}>
                <ConfirmationPanel
                  attempt={f().attempt}
                  payload={f().qrPayload}
                  via={f().via}
                  onPhoneNotAtHand={usePhoneNotAtHand}
                  onBack={() => void leaveFlow()}
                />
              </LazyErrorBoundary>
            )}
          </Match>
          <Match when={loginFlow().step === "totp"}>
            <LazyErrorBoundary name="TotpStepPanel" fallback={<StepLoadFailed />}>
              <TotpStepPanel
                error={loginFlowError()}
                busy={loginFlowBusy()}
                onSubmit={handleTotp}
                onBack={() => void leaveFlow()}
              />
            </LazyErrorBoundary>
          </Match>
          <Match when={(() => { const f = loginFlow(); return f.step === "ended" ? f : null; })()}>
            {(f) => (
              <LazyErrorBoundary name="AttemptEnded" fallback={<StepLoadFailed />}>
                <AttemptEnded
                  state={f().state}
                  via={f().via}
                  onRetry={() => void retryLoginFlow()}
                  onBack={() => void leaveFlow()}
                />
              </LazyErrorBoundary>
            )}
          </Match>
          <Match when={askServer()}>
            <LazyErrorBoundary name="ServerChoice" fallback={<StepLoadFailed />}>
              <ServerChoice
                current={serverUrl()}
                onChosen={useServer}
                onCancel={() => setChangingServer(false)}
              />
            </LazyErrorBoundary>
          </Match>
          <Match when={overrideSettled() && loginFlow().step === "form"}>
          <Show when={unfinishedRegistration()}>
            {(server) => (
              <div class="mb-4 flex items-center justify-between gap-3 p-3 rounded-lg border border-white/10 bg-white/5 text-sm text-text-primary" role="status">
                <span>{t("auth.bind.waiting", { host: hostOf(server()) })}</span>
                <A href="/register/bind" class="shrink-0 underline py-2">{t("auth.bind.continue")}</A>
              </div>
            )}
          </Show>
          <Show when={desktop && serverUrl()}>
            <div class="mb-4 flex items-center justify-between gap-3 text-sm text-text-secondary">
              <span class="min-w-0 truncate" title={serverUrl()}>
                {t("signInServer.current", { host: serverHost() })}
              </span>
              <button
                type="button"
                class="shrink-0 min-h-11 px-2 underline text-text-primary state-disabled"
                data-testid="login-change-server"
                disabled={authState.isLoading || loginFlowBusy() || passkeyBusy() || !!oidcLoading()}
                onClick={() => setChangingServer(true)}
              >
                {t("signInServer.change")}
              </button>
            </div>
          </Show>
          {/* Passkeys first (F1) */}
          <Show when={showPasskey()}>
            <div class="mb-4 space-y-2">
              <PasskeyButton busy={passkeyBusy()} onClick={() => void handlePasskey()} />
              <Show when={desktop && passkeyBusy()}>
                <div role="status" class="p-3 rounded-lg border border-white/10 bg-white/5 text-sm text-text-primary space-y-2">
                  <p>{t("passkeys.login.browserHint")}</p>
                  <LinuxPasskeyHint />
                  <button
                    type="button"
                    class="w-full min-h-12 rounded-lg border border-white/10 text-text-primary hover:bg-white/10"
                    onClick={cancelPasskey}
                  >
                    {t("passkeys.login.cancel")}
                  </button>
                </div>
              </Show>
            </div>
          </Show>
          <button
            type="button"
            class="btn-primary w-full min-h-12 flex items-center justify-center gap-2 text-base mb-4"
            disabled={authState.isLoading || loginFlowBusy()}
            onClick={handlePhoneSignIn}
          >
            <Smartphone class="w-5 h-5" aria-hidden="true" />
            {t("auth.phone.signInButton")}
          </button>

          {/* SSO Buttons */}
          <Show when={showOidc()}>
            <div class="space-y-2 mb-4">
              <For each={settings()!.oidc_providers}>
                {(provider) => {
                  const Icon = providerIcon(provider.icon_hint);
                  return (
                    <button
                      type="button"
                      class="w-full min-h-12 flex items-center justify-center gap-3 px-4 py-2.5 rounded-lg border border-white/10 bg-white/5 hover:bg-white/10 text-text-primary text-base font-medium transition-colors"
                      disabled={authState.isLoading || !!oidcLoading()}
                      onClick={() => handleOidcLogin(provider)}
                    >
                      <Show
                        when={oidcLoading() !== provider.slug}
                        fallback={
                          <span class="w-4 h-4 border-2 border-white/30 border-t-white rounded-full animate-spin" />
                        }
                      >
                        <Icon class="w-4 h-4" />
                      </Show>
                      {t("auth.login.continueWith", { provider: provider.display_name })}
                    </button>
                  );
                }}
              </For>
            </div>
            <Show when={popupClosed()}>
              {(provider) => (
              <div class="mb-4 flex items-center justify-between gap-3 text-sm text-text-secondary" role="status">
                <span>{t("auth.login.popupClosed")}</span>
                <span class="flex shrink-0 gap-3">
                  <button type="button" class="underline" onClick={() => void handleOidcLogin(provider())}>
                    {t("common.tryAgain")}
                  </button>
                  <button type="button" class="underline" onClick={() => setPopupClosed(null)}>
                    {t("common.cancel")}
                  </button>
                </span>
              </div>
              )}
            </Show>
          </Show>

          <Show when={showLocalLogin()}>
            <div class="relative my-5">
              <div class="absolute inset-0 flex items-center">
                <div class="w-full border-t border-white/10" />
              </div>
              <div class="relative flex justify-center text-xs">
                <span class="bg-background-secondary px-3 text-text-secondary">
                  {t("auth.login.or")}
                </span>
              </div>
            </div>
          </Show>

          {/* Local Login Form */}
          <Show when={showLocalLogin()}>
            <form onSubmit={handleLogin} method="post" noValidate class="space-y-4">
              <div>
                <label for="login-username" class="block text-sm font-medium text-text-secondary mb-1">
                  {t("common.username")}
                </label>
                <input
                  id="login-username"
                  type="text"
                  class="input-field"
                  name="username"
                  autocomplete="username webauthn"
                  placeholder={t("auth.login.usernamePlaceholder")}
                  data-testid="login-username"
                  value={username()}
                  onInput={(e) => setUsername(e.currentTarget.value)}
                  disabled={authState.isLoading}
                  required
                />
              </div>

              <Show when={!passwordShown()}>
                <button
                  type="button"
                  class="w-full min-h-12 rounded-lg border border-white/10 text-base text-text-primary hover:bg-white/10"
                  data-testid="login-show-password"
                  onClick={showPassword}
                >
                  {t("auth.login.usePassword")}
                </button>
              </Show>

              <Show when={passwordShown()}>
              <div ref={passwordRow}>
                <label for="login-password" class="block text-sm font-medium text-text-secondary mb-1">
                  {t("auth.login.password")}
                </label>
                <PasswordInput
                  id="login-password"
                  class="input-field"
                  name="password"
                  autocomplete="current-password"
                  placeholder={t("auth.login.passwordPlaceholder")}
                  data-testid="login-password"
                  value={password()}
                  onInput={(e) => setPassword(e.currentTarget.value)}
                  disabled={authState.isLoading}
                  required
                />
              </div>
              </Show>

              <Show when={error()}>
                <div
                  role="alert"
                  class="p-3 rounded-md text-sm"
                  data-testid="login-error"
                  style={{"background-color":"var(--color-error-bg)","border":"1px solid var(--color-error-border)","color":"var(--color-error-text)"}}
                >
                  {error()}
                </div>
              </Show>

              <Show when={passwordShown()}>
              <button
                type="submit"
                class="btn-primary w-full min-h-12 flex items-center justify-center gap-2 text-base"
                data-testid="login-submit"
                disabled={authState.isLoading}
              >
                <Show
                  when={!authState.isLoading}
                  fallback={
                    <>
                      <span class="w-4 h-4 border-2 border-white/30 border-t-white rounded-full animate-spin" />
                      {t("auth.login.submitting")}
                    </>
                  }
                >
                  {t("common.login")}
                </Show>
              </button>
              </Show>
            </form>
          </Show>

          {/* Error display when no local login form */}
          <Show when={!showLocalLogin() && error()}>
            <div
              role="alert"
              class="p-3 rounded-md text-sm"
              style={{"background-color":"var(--color-error-bg)","border":"1px solid var(--color-error-border)","color":"var(--color-error-text)"}}
            >
              {error()}
            </div>
          </Show>

          <nav class="mt-5 flex flex-col items-center gap-2 text-base" aria-label={t("auth.login.helpLinks")}>
            <A href="/recover" class="text-primary auth-link py-2">
              {t("auth.login.lostPhone")}
            </A>
            <A href="/secure-account" class="text-primary auth-link py-2">
              {t("auth.login.secureAccount")}
            </A>
          </nav>

          <Show when={showRegisterLink()}>
            <p class="flex justify-center gap-1 text-sm text-text-secondary mt-4">
              <span>{t("auth.login.noAccount")}</span>
              <A
                href={
                  inviteReturnUrl()
                    ? `/register?returnUrl=${encodeURIComponent(inviteReturnUrl()!)}`
                    : "/register"
                }
                class="text-primary auth-link"
              >
                {t("auth.login.registerLink")}
              </A>
            </p>
          </Show>
          </Match>
        </Switch>
        </div>
      </div>
    </div>
  );
};

export default Login;
