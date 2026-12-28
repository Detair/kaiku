# PROJECT KNOWLEDGE BASE

Map of the repository and facts that are not obvious from one file. Rules that apply everywhere (licenses, security, git workflow, changelog, commands) are in `CLAUDE.md`.

## OVERVIEW

Self-hosted voice/text-chat platform for gaming communities: Axum server, Tauri 2 desktop client with a Solid.js frontend (also served as web client), Android client. PostgreSQL 18 + Valkey, optional S3-compatible storage. MIT OR Apache-2.0.

## STRUCTURE

```
./
├── server/             # Rust backend (axum, sqlx, webrtc-rs) → see server/AGENTS.md
├── client/             # Web and desktop client → see client/AGENTS.md
│   ├── src/            # Solid.js frontend (UnoCSS, Solid Router)
│   └── src-tauri/      # Rust backend (audio, crypto, WebRTC); vp8-decoder/ is its own crate
├── mobile/android/     # Android client → see mobile/android/AGENTS.md
├── shared/             # Shared Rust crates → see shared/AGENTS.md
│   ├── vc-common/      # A few shared types
│   └── vc-crypto/      # E2EE (vodozemac Olm/Megolm, recovery)
├── infra/              # Docker, Compose, Caddy → see infra/AGENTS.md
├── docs/               # Guides, operations, plans, roadmap
├── scripts/            # Dev setup, release and CI checks → see scripts/AGENTS.md
└── .sqlx/              # Offline query cache — COMMIT when queries change
```

## WHERE TO LOOK

| Task | Location | Notes |
|------|----------|-------|
| Add REST endpoint | `server/src/<feature>/` | Handlers in the feature module, wired in `server/src/api/mod.rs` |
| Add or change a WebSocket event | see "WebSocket protocol" below | Protocol change = BREAKING |
| Add Tauri command | `client/src-tauri/src/commands/` + register in `lib.rs` | Thin adapter pattern |
| Add UI component | `client/src/components/{domain}/` | Domain-organized |
| Add reactive store | `client/src/stores/` | `createStore` pattern, see existing |
| Add migration | `server/migrations/` | Forward-only, see `server/migrations/AGENTS.md` |
| Change permissions | `server/src/permissions/` | u64 bitflags; resolution order in `resolver.rs` |
| Voice/WebRTC | `server/src/voice/` + `client/src-tauri/src/webrtc/` | <50ms latency target |
| Auth changes | `server/src/auth/` | Security review required |
| E2EE crypto | `shared/vc-crypto/` + `client/src-tauri/src/crypto/` | vodozemac only, NEVER custom crypto |
| Admin features | `server/src/admin/` + `client/src/components/admin/` | Full session required; many routes also need elevation |
| Styling/themes | `client/src/styles/` + `client/uno.config.ts` | CSS variables, `data-theme` attribute |

## WebSocket protocol

The protocol is **not** defined in `shared/vc-common`. Each side has its own definitions, which must be changed together:

| Side | Files |
|------|-------|
| Server (authoritative) | `server/src/ws/events.rs` (`ClientEvent`, `ServerEvent`), handling in `server/src/ws/` |
| Web frontend (web and desktop) | `client/src/lib/types/events.ts`, handlers in `client/src/stores/websocket/`, browser transport in `client/src/lib/tauri/websocket.ts` |
| Desktop Rust | `client/src-tauri/src/network/websocket.rs`: typed `ClientEvent`; server events are forwarded to the webview as JSON |
| Android | `mobile/android/app/src/main/java/io/wolftown/kaiku/data/ws/` (`ClientEvent.kt`, `ServerEvent.kt`) |

## WORKSPACE

Rust workspace with 5 members (`Cargo.toml`): `server` (`vc-server`), `client/src-tauri` (`vc-client`), `client/src-tauri/vp8-decoder`, `shared/vc-common`, `shared/vc-crypto`. MSRV: Rust 1.100, edition 2021.

## CONVENTIONS

**Rust:**
- `unsafe_code = "forbid"` in the workspace lints
- Clippy: `all`, `pedantic` and `nursery` warnings (`[workspace.lints]` in Cargo.toml)
- rustfmt: 100-char lines, module-granularity imports, `StdExternalCrate` grouping
- Observability: `#[tracing::instrument]` on handlers and database functions; skip pools and secrets
- Modules: `mod.rs` + feature files per service

**TypeScript/Solid.js:**
- Strict mode, no unused locals/params
- No `as any` / `@ts-ignore` / `@ts-expect-error`
- Path alias: `@/*` → `./src/*`
- UnoCSS utility classes + CSS variable themes
- Props: NEVER destructure (breaks Solid.js reactivity)
- Lists: `<For>` not `.map()`

## ANTI-PATTERNS (THIS PROJECT)

- **No tokens in localStorage** — see `server/src/auth/AGENTS.md` for where they live
- **No logging private keys / decrypted content**
- **No mocking crypto ops** — use real vodozemac in tests
- **No console.log in prod** — stripped by the Vite build config

## COMMANDS

Test, lint and format commands are in `CLAUDE.md`; `make help` lists the development targets. Also:

```bash
npx playwright test       # E2E tests (in client/)
cargo deny check licenses

sqlx migrate run --source server/migrations
sqlx migrate add <name> --source server/migrations   # no -r: forward-only

make docker-up            # Development services (docker-compose.dev.yml)
make docker-down
```

## NOTES

- **Dual-mode client**: `isTauri()` in `client/src/lib/tauri/common.ts` branches native vs browser
- **Valkey** must be reachable at server start. During a later outage, general API and WebSocket rate limits fail open; authentication limits answer 503 unless `RATE_LIMIT_FAIL_OPEN=true` (`server/src/ratelimit/`)
- **S3** is optional: without credentials, or if the check at start fails, file uploads are disabled
- **Voice**: SFU (not MCU), the server forwards RTP and clients mix audio. UDP ports are ephemeral unless `VOICE_UDP_PORT_MIN`/`MAX` are set
- **E2EE**: turned off in v1.0 (`client/src/lib/featureFlags.ts`), messages are stored in plain text; the implementation for DMs uses vodozemac (Olm/Megolm); voice media uses DTLS-SRTP terminated at the server
- **Tech debt**: `docs/developer-guide/project/tech-debt.md`; roadmap next to it
