import { defineConfig } from "vitest/config";
import path from "path";
import solidPlugin from "vite-plugin-solid";
import pkg from "./package.json";

export default defineConfig({
  define: { __KAIKU_VERSION__: JSON.stringify(pkg.version) },
  // Compile Solid JSX in imported .tsx modules. Vite 8 (oxc) no longer
  // falls back to esbuild's tsconfig-driven JSX transform, which the
  // previously nested vite 7.3.1 relied on (cf. PR #517).
  plugins: [solidPlugin()],
  test: {
    environment: "jsdom",
    globals: true,
    include: ["src/**/*.test.ts", "src/**/*.test.tsx", "scripts/**/*.test.ts"],
    exclude: ["node_modules"],
    setupFiles: [
      // No session restore (a real refresh request) when a test imports the
      // auth module; see the file for how a test opts in.
      "./src/test/sessionRestoreSetup.ts",
      // The app loads its on-demand English areas in `initLocale` before the
      // first render; tests call `t()` without it.
      "./src/i18n/testSetup.ts",
    ],
    server: {
      deps: {
        // Ensure solid-js store uses the same browser build as user code
        inline: [/solid-js/, /@solidjs/],
      },
    },
  },
  resolve: {
    conditions: ["browser"],
    alias: {
      "@": path.resolve(__dirname, "./src"),
    },
  },
});
