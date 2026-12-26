# <span style="color: #88C0D0;">Security & Privacy</span>

> [!WARNING]  
> **Early Development Note:** Kaiku is heavily in development. Security features are currently being implemented and have *not* yet been audited. Do not rely on Kaiku for sensitive communication in its current pre-release state.

You host Kaiku yourself, so your conversations are stored on a server you control and nowhere else.

**Whoever runs the server can read the messages stored on it.** End-to-end encryption, which would rule that out, is not part of v1.0.

---

## <span style="color: #88C0D0;">What is encrypted</span>

| Data | Protection | Who can read it |
|---|---|---|
| Messages and files on the way | TLS 1.3 between the apps and the server | the server |
| Voice, video, screen share on the way | DTLS-SRTP between the apps and the server, for calls as well as for voice channels | the server, which forwards the streams |
| Messages and files on the server | none of its own; encrypt the disk (for example LUKS) and the backups | whoever runs the server |
| Passwords | Argon2id hash | nobody |
| Authenticator secrets, provider and webhook secrets | AES-256-GCM with `MFA_ENCRYPTION_KEY` | the server |

## <span style="color: #88C0D0;">End-to-End Encryption (planned)</span>

The code contains an implementation for direct messages (Olm and Megolm), but it is turned off in v1.0: the switch is fixed when the app is built, and only the desktop app has it so far, not the browser or the Android app. It is to return after v1.0. Design: [Encryption Architecture](encryption.md).

---

## <span style="color: #88C0D0;">Desktop Sign-in with an Identity Provider</span>

- The desktop app starts SSO itself (it identifies as the desktop app and sends a one-time challenge), opens the provider in the system browser and receives only a one-time code on a temporary local address. It redeems the code with a secret that never leaves the app; tokens never pass through the browser.
- The code is valid for 60 seconds, works once and only for the app that started the sign-in. The app ignores any other request to its temporary address.
- **Accepted boundary:** software already running on the same computer (malware, another local user's process listening on loopback) is outside what this flow can protect against, as for any loopback sign-in (RFC 8252).

---

## <span style="color: #88C0D0;">Data Sovereignty Defaults</span>

- **No Telemetry**: The Kaiku client contains no analytics. Crash reports (Sentry) exist only in builds that were given an address for them (`VITE_SENTRY_DSN`).
- **Verifiable Builds**: As an open-source tool, our build pipelines and dependencies will be strictly verifiable to ensure the binary you download directly matches the public Rust source code.
