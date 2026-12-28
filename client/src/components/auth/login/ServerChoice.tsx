/**
 * Desktop sign-in: which Kaiku server to use. The app comes from one place
 * for everybody, so it knows no server until the person names theirs. The
 * address is taken only after the server there answered as a Kaiku server.
 */
import { Component, createSignal, onCleanup, onMount, Show } from "solid-js";
import { fetchServerSettings } from "@/lib/tauri";
import { normalizeServerAddress } from "@/lib/serverAddress";
import { t } from "@/i18n";

interface ServerChoiceProps {
  /** The server in use, `""` when none is known yet. */
  current: string;
  onChosen: (url: string) => void;
  /** Back to the form without a change (only offered with a server in use). */
  onCancel: () => void;
}

const PROBLEMS = {
  blank: "signInServer.blank",
  not_secure: "signInServer.notSecure",
  malformed: "signInServer.malformed",
} as const;

const ServerChoice: Component<ServerChoiceProps> = (props) => {
  const [address, setAddress] = createSignal(props.current);
  const [error, setError] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  let input: HTMLInputElement | undefined;
  let disposed = false;
  onMount(() => input?.focus());
  onCleanup(() => { disposed = true; });

  const connect = async (e: Event) => {
    e.preventDefault();
    if (busy()) return;
    setError("");
    const parsed = normalizeServerAddress(address());
    if (!parsed.ok) {
      setError(t(PROBLEMS[parsed.problem]));
      return;
    }
    setBusy(true);
    try {
      const settings = await fetchServerSettings(parsed.url);
      if (disposed) return;
      // Another web server may answer with something else.
      if (
        typeof settings?.registration_policy !== "string" ||
        !settings.auth_methods ||
        !Array.isArray(settings.oidc_providers)
      ) {
        throw new Error("not a Kaiku server");
      }
      props.onChosen(parsed.url);
    } catch (err) {
      if (disposed) return;
      console.warn("[ServerChoice] No Kaiku server there:", err instanceof Error ? err.message : err);
      setError(t("signInServer.unreachable"));
    } finally {
      if (!disposed) setBusy(false);
    }
  };

  return (
    <form onSubmit={connect} noValidate class="space-y-4" data-testid="server-choice">
      <div>
        <label for="login-server" class="block text-sm font-medium text-text-secondary mb-1">
          {t("signInServer.label")}
        </label>
        <input
          ref={input}
          id="login-server"
          type="text"
          inputMode="url"
          autocomplete="off"
          autocapitalize="off"
          spellcheck={false}
          class="input-field"
          placeholder={t("signInServer.placeholder")}
          aria-describedby="login-server-hint"
          value={address()}
          onInput={(e) => setAddress(e.currentTarget.value)}
          disabled={busy()}
        />
        <p id="login-server-hint" class="mt-1 text-sm text-text-secondary">{t("signInServer.hint")}</p>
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
      <button type="submit" class="btn-primary w-full min-h-12 text-base" disabled={busy()}>
        {busy() ? t("signInServer.connecting") : t("signInServer.connect")}
      </button>
      <Show when={props.current}>
        <button
          type="button"
          class="w-full min-h-12 rounded-lg border border-white/10 text-base text-text-primary hover:bg-white/10"
          onClick={() => props.onCancel()}
        >
          {t("common.cancel")}
        </button>
      </Show>
    </form>
  );
};

export default ServerChoice;
