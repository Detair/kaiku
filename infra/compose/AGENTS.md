# Docker Compose

**Parent:** [../AGENTS.md](../AGENTS.md)

## Purpose

The production / self-hosting stack: server, web client, Caddy, PostgreSQL, Valkey, coturn, RustFS and an optional monitoring profile. The images are `ghcr.io/detair/kaiku-server` and `ghcr.io/detair/kaiku-web`, chosen with the required `KAIKU_VERSION`. The development services (PostgreSQL, Valkey, RustFS, MailHog) are defined in `docker-compose.dev.yml` in the repository root.

## Key Files

| File | Purpose |
|------|---------|
| `docker-compose.yml` | Production stack (see "Production stack" below) |
| `Caddyfile` | Reverse proxy routing: server paths to `server`, the rest to `web` |
| `.env.beta` | Template for `.env` (read by `scripts/check_compose_hardening.py`) |

## For AI Agents

### Production stack (`docker-compose.yml`)

The production/self-hosting stack hardens a few things. `scripts/check_compose_hardening.py` (run in CI) guards them:

- `coturn` sits on its own `turn` network (never `voicechat`) and runs with `--no-multicast-peers`, `--no-tcp-relay` and `--denied-peer-ip=` ranges for private, loopback and link-local space.
- `VALKEY_PASSWORD` is required; it must be hex (URL-safe) because it is embedded in `REDIS_URL`. The healthcheck authenticates with `REDISCLI_AUTH`.
- `CORS_ALLOWED_ORIGINS` is required; `RATE_LIMIT_TRUSTED_PROXIES` comes from `KAIKU_NET_SUBNET`. Do not reintroduce `RATE_LIMIT_TRUST_PROXY`.
- `PUBLIC_IP` is forwarded to the server so the SFU advertises its public address.
- `KAIKU_VERSION` is required: it selects the tag of the `ghcr.io/detair/kaiku-server` and `ghcr.io/detair/kaiku-web` images (no `latest` exists until a final release; release candidates are published only under their version).
- Every other image is pinned to a version, or to a digest where the publisher has no version tags (Bitnami). `POSTGRES_IMAGE` overrides the PostgreSQL image for installations whose data has an older major version (`docs/ops/upgrade-playbook.md`). Raising the pins: `docs/ops/release-runbook.md`, section 5.
