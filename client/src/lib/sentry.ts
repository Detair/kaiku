// Sentry browser wrapper for Tauri webview
// Only active when running inside Tauri (isTauri()) and VITE_SENTRY_DSN set.
import * as Sentry from "@sentry/browser";
import { isTauri } from "@/lib/tauri/common";

export function initSentry(): void {
  const dsn = import.meta.env.VITE_SENTRY_DSN as string | undefined;
  if (!dsn || !isTauri()) return;

  Sentry.init({
    dsn,
    release: import.meta.env.VITE_APP_VERSION as string | undefined,
    environment: import.meta.env.VITE_APP_ENV ?? "development",
    tracesSampleRate: 0.05,
    // Sentry 11 collects all of this unless each category is switched off.
    dataCollection: {
      userInfo: false,
      cookies: false,
      httpHeaders: false,
      httpBodies: [],
      urlQueryParams: false,
      graphQL: { document: false, variables: false },
      genAI: { inputs: false, outputs: false },
      mcp: { inputs: false, outputs: false },
      databaseQueryData: false,
      queues: false,
      stackFrameVariables: false,
    },
    beforeSend(event) {
      // Strip query params that might contain tokens
      if (event.request?.url) {
        event.request.url = event.request.url.split("?")[0];
      }
      return event;
    },
    ignoreErrors: [
      "ResizeObserver loop limit exceeded",
      "Non-Error promise rejection captured",
    ],
  });
}
