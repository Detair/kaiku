# <span style="color: #88C0D0;">Deploying Your Pack (Self-Hosting Kaiku)</span>

> [!WARNING]  
> **Early Development Note:** Kaiku is heavily in development. The architecture and deployment strategies described here represent our current structural roadmap and are actively being built. They are not yet ready for production deployment.

Kaiku was built from day one to reject corporate data harvesting. Self-hosting is not a second-class feature; it is the **primary** way Kaiku is meant to be experienced. 

This guide will (eventually) cover everything you need to know to deploy Kaiku for your community, whether you are a group of five friends or a massive esports organization.

---

## <span style="color: #88C0D0;">Core Philosophy</span>
If you bring the hardware, you own the data. 

Unlike platforms like Discord or TeamSpeak, a self-hosted Kaiku node grants you absolute sovereignty over:
- Voice metadata and analytics
- All messages and files (stored on your server, readable for whoever runs it)
- Server roles and community metrics
- Uptime SLA and routing

## <span style="color: #88C0D0;">Admin guide index</span>

- **Sign-in (v1.0):** [The v1.0 login](features/login/README.md), with the
  [admin guide](features/login/admin-guide.md) (upgrade to v1.0, `kaiku-admin`, limits,
  troubleshooting), the [user guide](features/login/user-guide.md) to hand to family members and
  the [technical reference](features/login/technical-reference.md).
- **Accounts and phones:** [Creating family accounts](ops/creating-accounts.md),
  [Setting up phones for family members](ops/phone-setup.md), [Passkeys](ops/passkeys.md),
  [Sign-in and recovery (host CLI)](ops/sign-in-and-recovery.md).
- **Running the server:** [Deployment](ops/deployment.md), [Web client](ops/web-client.md),
  [Environment variables](configuration/environment.md), [Rate limiting](configuration/rate-limiting.md),
  [Android push](android-push.md), [Observability runbook](ops/observability-runbook.md).
- **Features:** [Channel permissions](features/channel-permissions.md),
  [Incoming webhooks](features/incoming-webhooks.md).

## <span style="color: #88C0D0;">Infrastructure Overview</span>
A standard Kaiku deployment (the Docker Compose stack in `infra/compose/`) consists of:

1. **The Kaiku Server** (`ghcr.io/detair/kaiku-server`): API, WebSocket and the voice media server, backed by PostgreSQL and Valkey.
2. **The Web Client** (`ghcr.io/detair/kaiku-web`): the browser application, served as static files. The desktop and Android apps connect to the same server.
3. **Caddy**: the reverse proxy that terminates TLS and routes server paths to the server and everything else to the web client.
4. **TURN/STUN Relay** (coturn): Necessary for bypassing strict NATs and firewalls so your users can always connect directly to each other.
5. **Object storage** (RustFS, optional): S3-compatible storage for uploads, avatars and emoji.

### Recommended Specs (Initial Estimate)
Because the Heavy Lifting (Voice Encoding/Decoding) is handled client-side via WebRTC, the server footprint is incredibly small.
- **CPU**: 1-2 vCores
- **RAM**: 1GB (Signaling is incredibly efficient)
- **Bandwidth**: Dependent on TURN relay usage.

---

## <span style="color: #88C0D0;">Deployment Scenarios</span>

### 1. The "Lone Wolf" (Docker Compose)
The fastest way to get a node online: `infra/compose/docker-compose.yml` starts the server, the web client, Caddy, PostgreSQL, Valkey, coturn and RustFS with one command. Follow the [Deployment guide](ops/deployment.md). You choose the release with `KAIKU_VERSION`; release candidates are published only under their version, and the desktop app does not update itself to a release candidate (install the newer version by hand).

### 2. The "Esports Org" (Kubernetes, coming soon)
For massive communities. Detailed Helm charts and documentation for deploying scalable replicas of the Signaling server behind a load balancer, with dedicated external TURN clusters.

## <span style="color: #88C0D0;">Voice NAT Traversal & Sovereignty (STUN/TURN)</span>

WebRTC needs a **STUN** server (to discover each client's public address) and,
for clients behind strict NATs/firewalls, a **TURN** relay. The bundled
`docker-compose.yml` runs a `coturn` instance that serves **both** on port
`3478`.

**Point STUN at your own coturn, not Google.** The server's default
`STUN_SERVER` is Google's public server (`stun:stun.l.google.com:19302`) so
voice works out of the box — but on a self-hosted node that still leaks every
client's IP-discovery request to a third party, defeating the point of
self-hosting. Set:

```env
STUN_SERVER=stun:<your-domain>:3478
TURN_SERVER=turn:<your-domain>:3478
TURN_SHARED_SECRET=<random 32+ byte hex>   # coturn use-auth-secret mode
```

`infra/scripts/setup-beta.sh` does this automatically (rewrites `STUN_SERVER`
to your domain and generates the shared secret). If you configure TURN but
leave STUN on Google, the server logs a startup **warning** flagging the leak.

TURN credentials are issued per-request as HMAC-SHA1 time-limited tokens
(RFC 5766), so no static password is stored client-side.

### Hardened defaults in the bundled compose file

The bundled `infra/compose/docker-compose.yml` ships with these settings:

- **Required variables.** `docker compose` refuses to start unless
  `VALKEY_PASSWORD` and `CORS_ALLOWED_ORIGINS` (e.g. `https://chat.example.com`)
  are set, next to the existing `POSTGRES_PASSWORD`, JWT keys, `DOMAIN` and
  `ACME_EMAIL`. Set `S3_ACCESS_KEY` / `S3_SECRET_KEY` when you use file
  uploads; they are passed to both RustFS and the server. The desktop app's
  origins are added by the server automatically.
- **Valkey password.** Use a hex password (`openssl rand -hex 24`). It is
  embedded in `REDIS_URL`, so characters such as `/`, `+`, `=` or `@`
  (typical for base64) break the URL. `setup-beta.sh` generates a hex password.
- **Trusted proxies.** The server trusts forwarded client addresses only from
  the compose network (`RATE_LIMIT_TRUSTED_PROXIES`, derived from
  `KAIKU_NET_SUBNET`).
- **`KAIKU_NET_SUBNET`** (default `172.31.250.0/24`): subnet of the compose
  application network. Change it if it collides with a LAN, VPN or other
  Docker network on the host.
- **`PUBLIC_IP`**: set it to the host's public address. The voice server
  advertises it in its ICE candidates, and the TURN server no longer relays to
  private addresses, so voice relies on it.
- **Voice UDP range** (`RTP_PORT_MIN`-`RTP_PORT_MAX`, default `10000`-`10100`):
  compose publishes this range and passes the same values to the server as
  `VOICE_UDP_PORT_MIN`/`VOICE_UDP_PORT_MAX`, so voice media binds only inside
  it. Forward exactly this UDP range 1:1 (same port numbers) on your router
  and firewall. Size it for at least 2 x concurrent voice participants x
  local addresses of the host, plus headroom; see
  [environment variables](configuration/environment.md).
- **Isolated TURN server.** `coturn` runs on its own `turn` network, cannot
  reach the application services, and refuses to relay to private, loopback,
  link-local and multicast addresses.

**Trade-off: no TURN/TCP relay.** coturn runs with `--no-tcp-relay`, so
relaying media over TCP is not available. Clients can still talk to the TURN
server over TCP (port 3478), but the relayed leg is UDP only. Clients on
networks that block all outgoing UDP cannot use voice through this TURN server.

### Upgrading existing deployments

When you update an existing compose installation:

1. **Add the required variables** to your `.env`: `KAIKU_VERSION` (the release to
   run, e.g. `1.0.0-rc.5`; the compose file no longer falls back to a
   `latest` image, which does not exist while only release candidates are
   published), `VALKEY_PASSWORD` and `CORS_ALLOWED_ORIGINS`. Compose refuses to
   start without them. The server image is now `ghcr.io/detair/kaiku-server`
   (the old name `ghcr.io/detair/kaiku/server` is not published).
2. **Use a hex Valkey password.** If your current password is base64 and
   contains `/`, `+` or `=`, generate a new one with `openssl rand -hex 24`,
   put it in `.env`, then recreate Valkey so it starts with the new password
   (`docker compose up -d --force-recreate valkey server`).
3. **Subnet change.** The application network now uses `KAIKU_NET_SUBNET`
   (default `172.31.250.0/24`). Docker cannot change the subnet of an existing
   network, so run `docker compose down` once (volumes are kept) and then
   `docker compose up -d` to recreate it. Pick another subnet if it overlaps
   with your own networks.
4. **Voice needs `PUBLIC_IP`.** Set it to the host's public address.
5. **No TURN over TCP relay.** Clients on networks that block all outgoing UDP
   can no longer relay voice through the bundled coturn.
6. **Rate-limit proxy setting.** Remove `RATE_LIMIT_TRUST_PROXY` from `.env`;
   it is replaced by `RATE_LIMIT_TRUSTED_PROXIES`, which the compose file now
   sets from `KAIKU_NET_SUBNET`.

---
*Documentation to be expanded as the implementation stabilizes.*
