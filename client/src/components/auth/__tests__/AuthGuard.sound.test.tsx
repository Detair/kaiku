import { expect, it, vi } from "vitest";
import { render } from "@solidjs/testing-library";
import { createRoot, createSignal } from "solid-js";

const sound = vi.hoisted(() => ({ initSoundService: vi.fn(async () => {}) }));
const auth = vi.hoisted(() => ({ signedIn: () => false as boolean }));
vi.mock("@/lib/sound", () => sound);
vi.mock("@solidjs/router", () => ({ useNavigate: () => vi.fn(), useLocation: () => ({ pathname: "/" }) }));
vi.mock("@/views/ForcedPasswordChange", () => ({ default: () => null }));
vi.mock("@/stores/auth", () => ({
  authState: { isInitialized: true, restorePending: false, passwordChangeRequired: false },
  initAuth: vi.fn(),
  isAuthenticated: () => auth.signedIn(),
  abandonRestore: vi.fn(),
  retryRestoreNow: vi.fn(),
}));

import AuthGuard from "../AuthGuard";

it("switches sounds and notifications on once someone is signed in", () => {
  const [signedIn, setSignedIn] = createRoot(() => createSignal(false));
  auth.signedIn = signedIn;
  render(() => <AuthGuard>app</AuthGuard>);
  expect(sound.initSoundService).not.toHaveBeenCalled();
  setSignedIn(true);
  expect(sound.initSoundService).toHaveBeenCalledTimes(1);
});
