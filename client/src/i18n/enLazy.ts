/**
 * English areas loaded before the first render but outside the startup
 * chunk (bundle budget): `locale.ts` imports this one module (one request),
 * `StartupGate` shows a reload if it cannot. `en.ts` adds them to the full
 * catalog for the `MessageKey` type, the i18n check and the tests.
 */
import { admin } from "./en/admin";
import { guildSettings } from "./en/guildSettings";
import { notifications } from "./en/notifications";
import { onboarding } from "./en/onboarding";
import { security } from "./en/security";
import { settings } from "./en/settings";
import { signInServer } from "./en/signInServer";
import { voice } from "./en/voice";
import { pages } from "./en/pages";

export const enLazy = {
  ...admin,
  ...guildSettings,
  ...settings,
  ...onboarding,
  ...voice,
  ...notifications,
  ...security,
  ...pages,
  ...signInServer,
} as const;
