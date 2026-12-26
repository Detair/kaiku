<!-- Parent: ../AGENTS.md -->
# Shared

## Purpose
Shared Rust libraries used by the server and the desktop client: a few common types and the E2EE primitives.

## Subdirectories
- `vc-common/` - Common types - see vc-common/AGENTS.md
- `vc-crypto/` - Cryptographic primitives - see vc-crypto/AGENTS.md

## For AI Agents

### Crate Purposes
| Crate | Usage | Description |
|-------|-------|-------------|
| `vc-common` | Server + desktop | Only `protocol::PcType` is used outside the crate |
| `vc-crypto` | Server + desktop | Olm/Megolm sessions, key types, recovery key and encrypted backup (server: key types only) |

### The WebSocket protocol is not here
`vc_common::protocol` still defines `ClientEvent` and `ServerEvent`, and `vc_common::types` defines domain types, but neither server nor client uses them. Do not add events or wire types there; see "WebSocket protocol" in the root `AGENTS.md`.

### Adding to Shared
When adding code here, consider:
1. Is it truly shared between server and client?
2. Does it need to be in sync across both?
3. Is it platform-independent (no server-only or client-only dependencies)?

### Critical: License Compliance
Any new dependencies in shared crates affect both server and client:
```bash
cargo deny check licenses
```

### Build and Test
```bash
# Test all shared crates
cargo test -p vc-common -p vc-crypto

# Check compilation
cargo check -p vc-common -p vc-crypto
```

Dependencies are listed in each crate's `Cargo.toml`.
