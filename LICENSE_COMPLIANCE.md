# License Compliance

This document tracks all direct third-party dependencies and their licenses for the Kaiku project.

**Project License:** MIT OR Apache-2.0 (Dual License)

**Last Updated:** 2026-04-07

---

## Rust Dependencies

### Async Runtime & Networking

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| tokio | 1.49 | MIT | Async runtime |
| futures | 0.3 | MIT OR Apache-2.0 | Async utilities and combinators |
| tokio-util | 0.7.18 | MIT | Async I/O helpers (server only) |
| tokio-tungstenite | 0.28 | MIT | WebSocket client/server |

### Web Framework & HTTP

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| axum | 0.8 | MIT | HTTP/WebSocket server framework |
| tower | 0.5 | MIT | Middleware framework |
| tower-http | 0.6 | MIT | HTTP middleware (CORS, compression, tracing) |
| reqwest | 0.13 | MIT OR Apache-2.0 | HTTP client (client + server dev-deps) |

### WebRTC & Voice

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| webrtc | 0.11 | MIT OR Apache-2.0 | WebRTC stack (SFU, DTLS-SRTP) |
| cpal | 0.17 | Apache-2.0 | Cross-platform audio I/O (client) |
| opus | 0.3 | MIT/Apache-2.0 | Opus audio codec bindings (client) |
| rodio | 0.21 | MIT OR Apache-2.0 | Audio playback (client) |
| nnnoiseless | 0.5 | BSD-3-Clause | Pure-Rust RNNoise port — VAD + noise suppression (client) |

### Database & Storage

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| sqlx | 0.8.6 | MIT OR Apache-2.0 | PostgreSQL async driver with compile-time query checking |
| fred | 10.1 | MIT | Valkey/Redis async client |
| rusqlite | 0.32 | MIT | SQLite for local client storage (bundled) |
| aws-sdk-s3 | 1.x | Apache-2.0 | S3-compatible object storage |
| aws-config | 1.x | Apache-2.0 | AWS SDK configuration |

### Authentication & Authorization

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| jsonwebtoken | 9.3 | MIT | JWT token creation and validation |
| argon2 | 0.5 | MIT OR Apache-2.0 | Argon2id password hashing |
| totp-rs | 5.7 | MIT | TOTP-based MFA with QR code generation |
| qrcodegen | 1.8 | MIT | Terminal QR code of the `kaiku-admin enroll` setup link (server) |
| flate2 | 1 | MIT OR Apache-2.0 | Reads the bundled gzip password blocklist (server; already in the tree via zip) |
| openidconnect | 3.5 | MIT | OpenID Connect / OAuth 2.0 client |
| webauthn-rs (+ webauthn-rs-core, webauthn-rs-proto, webauthn-attestation-ca, base64urlsafedata) | =0.5.5 | MPL-2.0 | Passkeys: WebAuthn relying party (server, C29); used unmodified |
| serde_cbor_2 | 0.13 | MIT OR Apache-2.0 | CBOR of the WebAuthn attestation object (passkey AAGUID; server) |
| webauthn-authenticator-rs | =0.5.5 | MPL-2.0 | Soft passkey for the WebAuthn tests (server dev-dependency only) |
| async-stream (+ async-stream-impl), pastey | 0.3 / 0.2 | MIT / MIT OR Apache-2.0 | Transitive dependencies of the webauthn crates |

### Cryptography & E2EE

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| vodozemac | 0.11 | Apache-2.0 | Olm/Megolm E2EE (Matrix protocol) |
| rustls | 0.23 | Apache-2.0 OR ISC OR MIT | TLS 1.3 implementation |
| aes-gcm | 0.10 | Apache-2.0 OR MIT | AES-GCM symmetric encryption |
| hkdf | 0.12 | MIT OR Apache-2.0 | HMAC-based key derivation |
| sha2 | 0.10 | MIT OR Apache-2.0 | SHA-256/SHA-512 hashing |
| zeroize | 1.8 | Apache-2.0 OR MIT | Secure memory zeroing for secrets |
| p256 | 0.13 | Apache-2.0 OR MIT | P-256 ECDSA verification of key-device signatures (server, verify only) |
| subtle | 2.6 | BSD-3-Clause | Constant-time comparison of sign-in secrets (server) |
| url | 2.5 | MIT OR Apache-2.0 | `PUBLIC_URL` origin parsing (server) |
| x509-parser | 0.16 | MIT OR Apache-2.0 | Reads the Android key-attestation leaf of a key-phone enrolment (server) |
| rcgen | 0.13 | MIT OR Apache-2.0 | Test attestation certificates (server dev-dependency only) |
| bs58 | 0.5 | MIT/Apache-2.0 | Base58 encoding for recovery keys (vc-crypto) |
| getrandom | 0.2 | MIT OR Apache-2.0 | OS-level random number generation (vc-crypto) |

### Serialization & Data

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| serde | 1.x | MIT OR Apache-2.0 | Serialization/deserialization framework |
| serde_json | 1.x | MIT OR Apache-2.0 | JSON serialization |
| uuid | 1.x | Apache-2.0 OR MIT | UUIDv7 generation |
| chrono | 0.4 | MIT OR Apache-2.0 | Date/time handling |
| bytes | 1.x | MIT | Byte buffer utilities |
| hex | 0.4 | MIT OR Apache-2.0 | Hex encoding/decoding |
| base64 | 0.22 | MIT OR Apache-2.0 | Base64 encoding/decoding |
| bitflags | 2.4 | MIT OR Apache-2.0 | Bitflag types for permissions |
| url | 2.5 | MIT OR Apache-2.0 | URL parsing (client) |

### Utilities

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| thiserror | 2.x | MIT OR Apache-2.0 | Derive macro for error types |
| anyhow | 1.x | MIT OR Apache-2.0 | Application-level error handling |
| rand | 0.8 | MIT OR Apache-2.0 | Random number generation |
| lazy_static | 1.4 | MIT OR Apache-2.0 | Lazily initialized statics |
| regex | 1.x | MIT OR Apache-2.0 | Regular expressions |
| dashmap | 6.1 | MIT | Lock-free concurrent hash map |
| validator | 0.20 | MIT | Input validation with derive macros |
| dotenvy | 0.15 | MIT | Environment variable loading (server) |

### API Documentation

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| utoipa | 5.4 | MIT OR Apache-2.0 | OpenAPI spec generation |
| utoipa-swagger-ui | 9.0 | MIT OR Apache-2.0 | Swagger UI serving |

### Content Processing

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| pulldown-cmark | 0.13 | MIT | Markdown parsing |
| mime_guess | 2.0 | MIT | MIME type detection for file uploads |
| image | 0.25 | MIT OR Apache-2.0 | Image encoding (PNG thumbnails) |

### Email

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| lettre | 0.11 | MIT | SMTP email transport (password reset, verification) |

### Screen Capture & Video Encoding (Client)

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| scap | 0.0.8 | MIT | Cross-platform screen capture |
| vpx-encode | 0.3 | MIT | VP9 video encoding (wraps libvpx, BSD-3-Clause) |
| openh264 | 0.6 | BSD-2-Clause | H.264 fallback encoding (Cisco patent-free binary) |

### Desktop Client (Tauri)

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| tauri | 2.x | Apache-2.0 OR MIT | Desktop application framework |
| tauri-build | 2.x | Apache-2.0 OR MIT | Build tooling for Tauri |
| tauri-plugin-shell | 2.x | Apache-2.0 OR MIT | Shell command plugin |
| keyring | 2.3 | MIT OR Apache-2.0 | OS keychain for secure credential storage |
| sysinfo | 0.34 | MIT | System/process information for capture sources |
| arboard | 3.6 | MIT OR Apache-2.0 | Clipboard access |
| zbus | 5.x | MIT | Linux only: detect a system tray host over D-Bus; open the xdg-desktop-portal ScreenCast session for screen sharing |

### Logging & Observability

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| tracing | 0.1 | MIT | Structured logging/tracing framework |
| tracing-subscriber | 0.3 | MIT | Log output formatting and filtering |

### Dev Dependencies (not shipped in production)

| Crate | Version | License | Usage |
|-------|---------|---------|-------|
| tokio-test | 0.4 | MIT | Async test utilities |
| serial_test | 3.2 | MIT | Sequential test execution |
| tempfile | 3.x | MIT OR Apache-2.0 | Temporary files for tests |

---

## JavaScript / TypeScript Dependencies

### Runtime Dependencies (shipped to users)

| Package | Version | License | Usage |
|---------|---------|---------|-------|
| solid-js | ^1.9.10 | MIT | Reactive UI framework |
| @solidjs/router | ^0.10.0 | MIT | Client-side routing |
| @tauri-apps/api | ^2.0.0 | Apache-2.0 OR MIT | Tauri IPC bridge |
| @tauri-apps/plugin-shell | ^2.0.0 | MIT OR Apache-2.0 | Shell command invocation |
| @floating-ui/dom | ^1.7.5 | MIT | Tooltip/popover positioning |
| dompurify | ^3.5.1 | MPL-2.0 OR Apache-2.0 | HTML sanitization (XSS prevention) |
| highlight.js | ^11.11.1 | BSD-3-Clause | Syntax highlighting for code blocks |
| marked | ^17.0.1 | MIT | Markdown rendering |
| mermaid | ^11.12.2 | MIT | Diagram rendering in messages |

### Dev Dependencies (not shipped in production)

| Package | Version | License | Usage |
|---------|---------|---------|-------|
| typescript | ^5.3.0 | Apache-2.0 | TypeScript compiler |
| vite | ^5.0.0 | MIT | Build tool and dev server |
| vite-plugin-solid | ^2.8.0 | MIT | Solid.js Vite integration |
| vitest | ^4.0.18 | MIT | Unit test framework |
| @playwright/test | ^1.57.0 | Apache-2.0 | E2E test framework |
| @solidjs/testing-library | ^0.8.10 | MIT | Component test utilities |
| jsdom | ^27.4.0 | MIT | DOM emulation for tests |
| eslint | ^8.0.0 | MIT | Linting |
| @typescript-eslint/eslint-plugin | ^6.0.0 | MIT | TypeScript lint rules |
| @typescript-eslint/parser | ^6.0.0 | BSD-2-Clause | TypeScript ESLint parser |
| eslint-plugin-solid | ^0.13.0 | MIT | Solid.js lint rules |
| prettier | ^3.0.0 | MIT | Code formatting |
| unocss | ^0.58.0 | MIT | Atomic CSS engine |
| @unocss/preset-uno | ^0.58.0 | MIT | Default UnoCSS preset |
| @unocss/preset-icons | ^0.58.0 | MIT | Icon preset for UnoCSS |
| @unocss/reset | ^0.58.0 | MIT | CSS reset |
| lucide-solid | ^0.300.0 | ISC | Icon library |
| @iconify-json/lucide | ^1.2.157 | ISC | Lucide icon data for UnoCSS `presetIcons` (dev dependency, build time only) |
| @rollup/plugin-commonjs | ^29.0.0 | MIT | CommonJS module support |
| @types/dompurify | ^3.2.0 | MIT | DOMPurify type definitions |
| @types/node | ^20.0.0 | MIT | Node.js type definitions |
| @tauri-apps/cli | ^2.0.0 | Apache-2.0 OR MIT | Tauri CLI tooling |

---

## Android Dependencies

Libraries of the Android client (`mobile/android/app/build.gradle.kts`) added for push notifications.

| Package | Version | License | Usage |
|---------|---------|---------|-------|
| androidx.work:work-runtime-ktx | 2.10.0 | Apache-2.0 | WorkManager: background fetch after a push wake signal |
| androidx.credentials:credentials | 1.6.0 | Apache-2.0 | Passkeys through Credential Manager (C29) |
| androidx.credentials:credentials-play-services-auth | 1.6.0 | Apache-2.0 | Credential Manager backend on Play services phones; pulls Play services client libraries (Android SDK licence, as firebase-messaging already does) |
| androidx.hilt:hilt-work | 1.2.0 | Apache-2.0 | Hilt dependency injection for WorkManager workers |
| androidx.hilt:hilt-compiler | 1.2.0 | Apache-2.0 | Annotation processor for `@HiltWorker` (build time only) |
| com.google.firebase:firebase-bom | 33.7.0 | Apache-2.0 | Version alignment for Firebase libraries (no code) |
| com.google.firebase:firebase-messaging | 24.1.0 (via BoM 33.7.0) | Apache-2.0 | FCM push transport; inactive in builds without `google-services.json` |
| org.jetbrains.kotlinx:kotlinx-coroutines-play-services | 1.9.0 | Apache-2.0 | `await()` for Play services / Firebase tasks |
| org.unifiedpush.android:connector | 3.0.10 | Apache-2.0 | UnifiedPush transport (receives the wake signal through a distributor app such as ntfy); released 2025-06-12 |
| com.google.crypto.tink:tink-android | 1.17.0 (released 2025-03-13; pinned directly, also used by androidx.security:security-crypto, replaces the connector's `tink` 1.17.0 to avoid duplicate classes) | Apache-2.0 | Web Push key handling inside the connector and encrypted preferences; Kaiku's UnifiedPush bodies are plaintext wake signals and are not decrypted with it |
| com.google.gms:google-services (Gradle plugin) | 4.4.2 | Apache-2.0 | Reads `google-services.json` at build time; applied only when the file exists (build time only) |
| androidx.biometric:biometric | 1.1.0 | Apache-2.0 | BiometricPrompt with a CryptoObject: the screen-lock confirmation before every signature of the phone's sign-in key |
| com.google.zxing:core | 3.5.3 | Apache-2.0 | Draws setup QR codes on the phone (encoder only; scanning stays with ML Kit) |

firebase-messaging pulls in Google Play services client libraries (e.g. `play-services-base`, already used for the TLS provider), which are distributed under the Android Software Development Kit License, like the existing Play services dependency.

---

## Fonts & Assets

### Press Start 2P

- **License:** SIL Open Font License 1.1 (OFL-1.1)
- **Source:** https://fonts.google.com/specimen/Press+Start+2P
- **Author:** CodeMan38 (Cody Boisclair)
- **Usage:** Bundled font for pixel art theme UI elements
- **Compliance:** OFL-1.1 permits bundling and redistribution with attribution. Font name may not be used for derived works without permission.

### VT323

- **License:** SIL Open Font License 1.1 (OFL-1.1)
- **Source:** https://fonts.google.com/specimen/VT323
- **Author:** Peter Hull
- **Usage:** Primary UI font for pixel art theme family
- **Compliance:** OFL-1.1 permits bundling and redistribution with attribution.

## Data Files

### Password blocklist (SecLists)

- **File:** `server/data/password-blocklist-top100k.txt.gz` (gzip of the unmodified list)
- **License:** MIT (Copyright (c) 2018 Daniel Miessler)
- **Source:** https://github.com/danielmiessler/SecLists, `Passwords/Common-Credentials/xato-net-10-million-passwords-100000.txt` (formerly `10-million-password-list-top-100000.txt`), commit `c205c36a445bff37f8e58a9ec829105cd4975c58`
- **Usage:** Offline blocklist of the 100 000 most common breached passwords; new passwords on the list are refused (spec B.1, NIST SP 800-63B §3.1.1.2). Embedded in the server binary.
- **Compliance:** MIT permits redistribution with the copyright and permission notice (`THIRD_PARTY_NOTICES.md`).

---

## Notable License Details

### ring (transitive dependency via rustls/webrtc)

- **License:** MIT AND ISC AND OpenSSL
- **Note:** The OpenSSL license has an advertising clause. This is handled via `deny.toml` clarification and is compatible with the project license.

### dompurify

- **License:** MPL-2.0 OR Apache-2.0
- **Note:** We use it under Apache-2.0 (the OR clause allows choosing either license). Fully compatible.

### webauthn-rs family (passkeys)

- **License:** MPL-2.0 (`webauthn-rs`, `webauthn-rs-core`, `webauthn-rs-proto`, `webauthn-attestation-ca`, `base64urlsafedata`; dev-only `webauthn-authenticator-rs`)
- **Note:** MPL-2.0 is file-level copyleft. The crates are used unmodified from crates.io, so no MPL obligation reaches Kaiku's own files; a modified copy would have to keep its files under MPL-2.0. The 0.5.x line verifies through `openssl` (Apache-2.0) / `openssl-sys` (MIT), already linked through `native-tls`.

### vpx-encode / libvpx

- **License:** MIT (vpx-encode crate), BSD-3-Clause (libvpx system library)
- **Note:** Both licenses are compatible with the project license.

### env-libvpx-sys (vendored)

- **License:** MPL-2.0
- **Location:** `third_party/env-libvpx-sys/` (crates.io 5.1.3, only the bindgen build-dependency bumped; see its README.md)
- **Note:** MPL-2.0 is file-level copyleft: the vendored files stay under MPL-2.0 (full text in `third_party/env-libvpx-sys/LICENSE`) with their origin documented, and the rest of the project is unaffected. Was already a transitive dependency (via vpx-encode and kaiku-vp8-decoder) before vendoring.

### libspa-sys / pipewire-sys (vendored)

- **License:** MIT (licence file kept in each directory)
- **Location:** `third_party/libspa-sys/`, `third_party/pipewire-sys/` (upstream pipewire-rs commit `93138d01`, version 0.8.0 on bindgen 0.72; see their README.md)
- **Note:** Linux only. Screen capture reads the xdg-desktop-portal ScreenCast stream with the `pipewire` 0.8 crate (MIT, direct dependency of the desktop client since 2026-11-20; the portal itself is reached over `zbus`, already a dependency). Were already transitive dependencies (via scap) before vendoring.

### openh264

- **License:** BSD-2-Clause (Rust bindings), Cisco Binary License (pre-built codec)
- **Note:** Cisco provides the OpenH264 binary under a patent-free license. The Rust crate auto-downloads the Cisco binary at build time.

---

## Checking Dependency Licenses

### Rust Dependencies

```bash
# Automated license enforcement (requires cargo-deny)
cargo install cargo-deny
cargo deny check licenses

# List all dependency licenses
cargo metadata --format-version 1 | python3 -c "
import json, sys
data = json.load(sys.stdin)
for pkg in sorted(data['packages'], key=lambda p: p['name']):
    print(f\"{pkg['name']} {pkg['version']} {pkg.get('license', 'UNKNOWN')}\")"
```

### JavaScript Dependencies

```bash
# Check for problematic licenses
bun pm licenses

# Or via node
node -e "
const fs = require('fs');
const pkg = JSON.parse(fs.readFileSync('client/package.json', 'utf8'));
const allDeps = {...pkg.dependencies, ...pkg.devDependencies};
for (const [name] of Object.entries(allDeps).sort()) {
  const dp = JSON.parse(fs.readFileSync('client/node_modules/' + name + '/package.json', 'utf8'));
  console.log(name, dp.version, dp.license);
}"
```

---

## Allowed Licenses

- MIT
- Apache-2.0
- Apache-2.0 WITH LLVM-exception
- BSD-2-Clause
- BSD-3-Clause
- BSL-1.0
- ISC
- Zlib
- CC0-1.0
- Unlicense
- MPL-2.0
- Unicode-DFS-2016
- OFL-1.1 (fonts only)
- OpenSSL (transitive, via ring)

## Prohibited Licenses

- GPL-2.0, GPL-2.0-only, GPL-2.0-or-later
- GPL-3.0, GPL-3.0-only, GPL-3.0-or-later
- AGPL-3.0, AGPL-3.0-only, AGPL-3.0-or-later
- LGPL-2.0, LGPL-2.1, LGPL-3.0 (for static linking)
- SSPL
- Proprietary

## Enforcement

License compliance is enforced via:

- **`deny.toml`** — Automated `cargo deny` checks for Rust dependencies
- **`libsignal-protocol`** — Explicitly banned (AGPL-3.0, incompatible)
- **CI/Manual** — Run `cargo deny check licenses` before adding new dependencies
