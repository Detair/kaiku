/**
 * MFA Setup Modal
 *
 * Step-by-step wizard for enabling TOTP-based MFA:
 * 1. Show QR code + secret for authenticator app
 * 2. Verify the first code
 * 3. Done; recovery codes are made under "Recovery codes" in the same settings
 */

import { Component, createSignal, Show, Match, Switch } from "solid-js";
import { X, ShieldCheck, QrCode, CircleCheck } from "lucide-solid";
import { mfaSetup, mfaVerify } from "@/lib/tauri";
import type { MfaSetupResponse } from "@/lib/tauri";
import { showToast } from "@/components/ui/Toast";
import QRCode from "qrcode";
import { createDialog } from "@/lib/a11y/dialog";
import { t } from "@/i18n";
import { HttpError } from "@/lib/tauri/common";
import { codeIs } from "@/lib/errorCode";
import { withStepUp } from "@/lib/stepUp";
import { securityErrorText } from "./security/securityErrors";

type Step = "qr" | "verify" | "done";

interface MfaSetupModalProps {
  onClose: () => void;
  /** The authenticator is on; the dialog still shows its last step. */
  onVerified: () => void;
}

const MfaSetupModal: Component<MfaSetupModalProps> = (props) => {
  const dialog = createDialog({ onClose: () => props.onClose() });

  const [step, setStep] = createSignal<Step>("qr");
  const [setupData, setSetupData] = createSignal<MfaSetupResponse | null>(null);
  const [verifyCode, setVerifyCode] = createSignal("");
  const [isLoading, setIsLoading] = createSignal(false);
  const [error, setError] = createSignal("");
  const [qrDataUrl, setQrDataUrl] = createSignal<string | null>(null);

  // Start setup on mount
  const startSetup = async () => {
    setIsLoading(true);
    setError("");
    try {
      const data = await mfaSetup();
      setSetupData(data);
      // Generate QR code client-side to avoid leaking the TOTP secret to external services
      const dataUrl = await QRCode.toDataURL(data.qr_code_url, {
        width: 200,
        margin: 1,
      });
      setQrDataUrl(dataUrl);
      setStep("qr");
    } catch (err) {
      setError(securityErrorText(err, "security.totp.failed") ?? "");
    } finally {
      setIsLoading(false);
    }
  };

  // Call setup immediately
  startSetup();

  const handleVerify = async (e: Event) => {
    e.preventDefault();
    if (!verifyCode().trim()) {
      setError(t("security.totp.setup.codeMissing"));
      return;
    }

    setIsLoading(true);
    setError("");
    try {
      // C27: `/auth/mfa/setup` only checks the `totp.set` grant, verify
      // spends it. A scan that took longer than the grant (300 s) gets one
      // new step-up and one retry (Argon review 3 #1).
      const verify = () => mfaVerify(verifyCode());
      try {
        await verify();
      } catch (err) {
        if (!(err instanceof HttpError && codeIs(err.code, "STEP_UP_REQUIRED"))) throw err;
        await withStepUp({ action: "totp.set", target: "", targetLabel: "" }, verify);
      }
      setStep("done");
      // Now, not with the "Close" button: the dialog can be left in other ways.
      props.onVerified();
      showToast({
        type: "success",
        title: t("security.totp.enabledToast"),
        duration: 5000,
      });
    } catch (err) {
      setError(securityErrorText(err, "security.totp.failed") ?? "");
    } finally {
      setIsLoading(false);
    }
  };

  return (
    <div
      class="fixed inset-0 z-50 flex items-center justify-center bg-black/60"
      onClick={props.onClose}
    >
      <div
        {...dialog.dialogProps}
        ref={dialog.ref}
        class="bg-background-secondary rounded-xl shadow-2xl w-full max-w-lg mx-4 max-h-[90vh] overflow-y-auto"
        onClick={(e) => e.stopPropagation()}
      >
        {/* Header */}
        <div class="flex items-center justify-between p-4 border-b border-white/10">
          <div class="flex items-center gap-3">
            <ShieldCheck class="w-5 h-5 text-accent-primary" />
            <h2 id={dialog.titleId} class="text-lg font-semibold text-text-primary">
              {t("security.totp.enable")}
            </h2>
          </div>
          <button
            type="button"
            aria-label={t("common.close")}
            onClick={props.onClose}
            class="p-1.5 hover:bg-white/10 rounded-lg transition-colors text-text-secondary"
          >
            <X class="w-5 h-5" />
          </button>
        </div>

        {/* Content */}
        <div class="p-6">
          <Switch>
            {/* Step 1: QR Code */}
            <Match when={step() === "qr"}>
              <div class="space-y-4">
                <div class="flex items-center gap-2 text-sm text-text-secondary">
                  <div class="w-6 h-6 rounded-full bg-accent-primary text-on-accent flex items-center justify-center text-xs font-bold">
                    1
                  </div>
                  <span>{t("security.totp.setup.scan")}</span>
                </div>

                <Show
                  when={setupData()}
                  fallback={
                    <div class="flex justify-center py-8">
                      <span class="w-8 h-8 border-2 border-white/30 border-t-accent-primary rounded-full animate-spin" />
                    </div>
                  }
                >
                  <div class="flex flex-col items-center gap-4">
                    {/* QR Code - generated client-side to keep TOTP secret local */}
                    <div class="p-4 bg-white rounded-xl">
                      <Show
                        when={qrDataUrl()}
                        fallback={
                          <div class="w-48 h-48 flex items-center justify-center">
                            <span class="w-6 h-6 border-2 border-gray-300 border-t-gray-600 rounded-full animate-spin" />
                          </div>
                        }
                      >
                        <img
                          src={qrDataUrl()!}
                          alt={t("auth.request.totpQrAlt")}
                          class="w-48 h-48"
                        />
                      </Show>
                    </div>

                    <div class="w-full">
                      <p class="text-xs text-text-secondary mb-1">
                        {t("security.totp.setup.secret")}
                      </p>
                      <div class="flex items-center gap-2">
                        <code class="flex-1 px-3 py-2 bg-white/5 rounded-lg font-mono text-sm text-text-primary select-all break-all">
                          {setupData()!.secret}
                        </code>
                        <button
                          onClick={async () => {
                            await navigator.clipboard.writeText(
                              setupData()!.secret,
                            );
                            showToast({
                              type: "success",
                              title: t("security.totp.setup.copied"),
                              duration: 2000,
                            });
                          }}
                          class="px-3 py-2 bg-white/10 hover:bg-white/20 rounded-lg transition-colors text-text-secondary text-xs"
                        >
                          {t("common.copy")}
                        </button>
                      </div>
                    </div>
                  </div>
                </Show>

                <Show when={error()}>
                  <div
                    class="p-3 rounded-md text-sm"
                    style={{"background-color":"var(--color-error-bg)","border":"1px solid var(--color-error-border)","color":"var(--color-error-text)"}}
                  >
                    {error()}
                  </div>
                </Show>

                <button
                  onClick={() => {
                    setStep("verify");
                    setError("");
                  }}
                  class="btn-primary w-full"
                  disabled={!setupData() || isLoading()}
                >
                  {t("security.totp.setup.next")}
                </button>
              </div>
            </Match>

            {/* Step 2: Verify Code */}
            <Match when={step() === "verify"}>
              <form onSubmit={handleVerify} class="space-y-4">
                <div class="flex items-center gap-2 text-sm text-text-secondary">
                  <div class="w-6 h-6 rounded-full bg-accent-primary text-on-accent flex items-center justify-center text-xs font-bold">
                    2
                  </div>
                  <span>{t("security.totp.setup.enterCode")}</span>
                </div>

                <div class="flex items-center gap-3 p-3 bg-accent-primary/10 border border-accent-primary/20 rounded-lg">
                  <QrCode class="w-5 h-5 text-accent-primary flex-shrink-0" />
                  <p class="text-sm text-text-secondary">
                    {t("security.totp.setup.codeHint")}
                  </p>
                </div>

                <div>
                  <label for="mfa-setup-code" class="block text-sm font-medium text-text-secondary mb-1">
                    {t("security.totp.setup.codeLabel")}
                  </label>
                  <input
                    id="mfa-setup-code"
                    type="text"
                    inputmode="numeric"
                    autocomplete="one-time-code"
                    class="input-field font-mono text-center text-lg tracking-widest"
                    value={verifyCode()}
                    onInput={(e) =>
                      setVerifyCode(e.currentTarget.value.replace(/\s/g, ""))
                    }
                    disabled={isLoading()}
                    maxLength={6}
                    autofocus
                    required
                  />
                </div>

                <Show when={error()}>
                  <div
                    class="p-3 rounded-md text-sm"
                    style={{"background-color":"var(--color-error-bg)","border":"1px solid var(--color-error-border)","color":"var(--color-error-text)"}}
                  >
                    {error()}
                  </div>
                </Show>

                <div class="flex gap-2">
                  <button
                    type="button"
                    onClick={() => {
                      setStep("qr");
                      setError("");
                    }}
                    class="flex-1 px-4 py-2 bg-white/10 hover:bg-white/20 rounded-lg transition-colors text-text-primary"
                  >
                    {t("auth.flow.back")}
                  </button>
                  <button
                    type="submit"
                    class="flex-1 btn-primary flex items-center justify-center gap-2"
                    disabled={isLoading()}
                  >
                    <Show
                      when={!isLoading()}
                      fallback={
                        <>
                          <span class="w-4 h-4 border-2 border-white/30 border-t-white rounded-full animate-spin" />
                          {t("security.totp.setup.verifying")}
                        </>
                      }
                    >
                      {t("security.totp.setup.verify")}
                    </Show>
                  </button>
                </div>
              </form>
            </Match>

            {/* Step 3: Done */}
            <Match when={step() === "done"}>
              <div class="space-y-4">
                <div class="flex items-start gap-3" role="status">
                  <CircleCheck class="w-5 h-5 text-status-success flex-shrink-0 mt-0.5" aria-hidden="true" />
                  <div class="space-y-2">
                    <p class="font-medium text-text-primary">{t("security.totp.setup.done")}</p>
                    <p class="text-sm text-text-primary">{t("security.totp.setup.doneBody")}</p>
                  </div>
                </div>
                <button onClick={() => props.onClose()} class="btn-primary w-full min-h-12">
                  {t("common.close")}
                </button>
              </div>
            </Match>
          </Switch>
        </div>
      </div>
    </div>
  );
};

export default MfaSetupModal;
