# Server Environment Variables

The Kaiku server image (`ghcr.io/detair/kaiku-server:<version>`) is configured with
environment variables only.

## Image contract

- **Env vars only.** No configuration files are baked into the image; the binary reads
  everything from its environment at startup. Without `DATABASE_URL` it exits with
  `DATABASE_URL must be set`.
- **Migrations ship in the image** at `/app/migrations`. `/app` contains exactly
  `vc-server` and `migrations`.
- **Tags.** `<version>` (no leading `v`) for every release, including release candidates.
  `latest` only moves for final (non-pre-release) versions. Builds of `main` are tagged
  `main` and `sha-<short>` and never `latest`.
- Platform: `linux/amd64`. Runs as UID 1001. HTTP on `8080`.
- **Docker Compose.** The shipped `infra/compose/docker-compose.yml` passes only the
  variables listed under the `server` service's `environment:` to the container
  (`KAIKU_VERSION` in `.env` chooses the image tag). Any other variable on this page,
  for example `JWT_ACCESS_EXPIRY`, `ALLOWED_MIME_TYPES` or the individual `RATE_LIMIT_*`
  limits, has no effect from `.env` until you add a line such as
  `- JWT_ACCESS_EXPIRY=${JWT_ACCESS_EXPIRY:-900}` to that list. Compose also takes the
  database name (`voicechat`) from its own file, and derives `PUBLIC_URL` from `DOMAIN`.

"Required" means the server refuses to start without the variable. Boolean variables accept
`true` or `1` (case-insensitive); anything else is false. An empty value counts as unset for
variables marked "empty = unset".

## Server

| Variable | Required / default | Purpose |
|----------|--------------------|---------|
| `BIND_ADDRESS` | `0.0.0.0:8080` | Address and port the HTTP server listens on |
| `KAIKU_ENV` | `production` | Deployment environment name |
| `PUBLIC_BASE_URL` | unset (empty = unset) | Public base URL for absolute URLs handed to external services (webhook execute URLs); falls back to the request Host header |
| `PUBLIC_IP` | unset (empty = unset) | Public IP advertised for voice (WebRTC) connections (NAT 1:1 mapping). Required when the server runs behind NAT or in a container so clients can reach the SFU. The advertised candidate port is the bound port (no port translation), so the firewall/NAT must forward the identical UDP port numbers 1:1, including the `VOICE_UDP_PORT_MIN`-`VOICE_UDP_PORT_MAX` range. A `PUBLIC_IP` of the family excluded by `VOICE_ICE_IP_FAMILY` is ignored (a warning is logged). It is not auto-detected: the voice server offers only its own host addresses (no STUN on its side), so without it a server whose addresses are all private is unreachable from outside (a warning is logged at start) |
| `CORS_ALLOWED_ORIGINS` | `*` | Comma-separated list of allowed CORS origins. The desktop app origins `tauri://localhost`, `http://tauri.localhost` and `https://tauri.localhost` are added automatically to an explicit list |
| `ENABLE_API_DOCS` | `false` in release builds | Serve the OpenAPI docs |
| `ENABLE_GUILD_DISCOVERY` | `true` | Enable the public server browser (guild discovery). When off, `/api/settings` reports `guild_discovery: false` and clients hide the Explore button and all discovery options |
| `MIN_CLIENT_VERSION_WEB` | unset | Oldest web client version this server supports, as `MAJOR.MINOR.PATCH` with an optional pre-release (`1.0.0`, `1.0.0-rc.6`). Published in `GET /api/settings` as `min_client_version.web`; older clients ask the user to update. Any other format stops the start with an error. Unset: `null`, no minimum |
| `MIN_CLIENT_VERSION_DESKTOP` | unset | The same for the desktop app (`min_client_version.desktop`) |
| `MIN_CLIENT_VERSION_ANDROID` | unset | The same for the Android app (`min_client_version.android`) |
| `MAX_SESSIONS_PER_USER` | `50` | At most this many open sessions per account (1–1000); a new sign-in beyond that ends the least recently used session, and the account gets a security notice |
| `WS_MAX_CONNECTIONS_PER_USER` | `10` | At most this many open WebSocket connections per account (at least 1). A further connection is refused: HTTP 429 `TOO_MANY_CONNECTIONS` when the token comes in the handshake, otherwise close code 1013 right after the `authenticate` frame |
| `WS_MAX_CONNECTIONS_PER_IP` | `30` | At most this many open WebSocket connections per client address (at least 1; IPv6 counted per /64). The address is determined like for rate limiting (an IPv4 client on a dual-stack listener counts as its IPv4 address), so set `RATE_LIMIT_TRUSTED_PROXIES` behind a reverse proxy, or every client counts as the proxy and the cap applies to the whole server; the server logs a warning at startup when no trusted proxy is set and it does not listen on loopback only. A connection that has not authenticated yet counts too and must send its `authenticate` frame within 5 s. A further connection gets HTTP 429 `TOO_MANY_CONNECTIONS` |
| `ACCOUNT_REQUEST_DELAY_HOURS` | `24` | How long an account request (recovery, "Secure my account", an admin setup of an existing account) waits before it can complete (24–72). A recovery contact protects requests only once it was confirmed at least this long before |
| `KAIKU_OPTIONAL_FEATURES` | unset (all off) | Comma-separated list of optional features to turn on: `forum` (forum channels), `announcements` (announcement channels and crossposting), `events` (scheduled events and their reminders), `screening` (membership screening). While a feature is off, its routes answer 404 `FEATURE_DISABLED`, new channels of that type are refused, crossposts and event reminders do not run, and members are never held for screening (members already waiting are treated as accepted until screening is turned on again). Existing data is kept and comes back when the feature is turned on again. Unknown names are logged as a warning at startup and ignored |
| `MAX_GUILDS_PER_USER` | `100` | Guilds a user can join (minimum 1) |
| `MAX_MEMBERS_PER_GUILD` | `1000` | Members per guild (minimum 1) |
| `MAX_CHANNELS_PER_GUILD` | `200` | Channels per guild (minimum 1) |
| `MAX_ROLES_PER_GUILD` | `50` | Roles per guild (minimum 1) |
| `MAX_EMOJIS_PER_GUILD` | `50` | Custom emojis per guild (minimum 1) |
| `MAX_BOTS_PER_GUILD` | `10` | Bots per guild (minimum 1) |
| `MAX_WEBHOOKS_PER_APP` | `5` | Webhooks per bot application (minimum 1) |
| `MAX_WORKSPACES_PER_USER` | `20` | Workspaces per user (minimum 1) |
| `MAX_ENTRIES_PER_WORKSPACE` | `50` | Entries per workspace (minimum 1) |
| `MAX_PAGES_PER_GUILD` | `10` | Pages per guild (minimum 1) |
| `MAX_REVISIONS_PER_PAGE` | `25` | Revisions kept per page (minimum 1) |

## Database

| Variable | Required / default | Purpose |
|----------|--------------------|---------|
| `DATABASE_URL` | **required** | PostgreSQL connection string |

## Valkey

| Variable | Required / default | Purpose |
|----------|--------------------|---------|
| `REDIS_URL` | `redis://localhost:6379` | Valkey (Redis-compatible) connection URL |
| `VALKEY_COMMAND_TIMEOUT_MS` | `3000` | How long a Valkey command, connect or reconnect handshake may take before it fails, in milliseconds. While Valkey is unavailable, requests fail quickly instead of waiting: signed-in requests get `503`, general rate limits and presence fail open. Must be an integer from `1` to `4999` (below the 5 s WebSocket ready timeout); any other value stops the server at startup |

Rate limiting also uses Valkey; see [rate-limiting.md](rate-limiting.md).

## Authentication

| Variable | Required / default | Purpose |
|----------|--------------------|---------|
| `JWT_PRIVATE_KEY` | **required** | Base64-encoded PEM private key that signs access tokens |
| `JWT_PUBLIC_KEY` | **required** | Base64-encoded PEM public key that verifies access tokens |
| `JWT_ACCESS_EXPIRY` | `900` | Access token lifetime in seconds |
| `JWT_REFRESH_EXPIRY` | `604800` | Refresh token lifetime in seconds (7 days) |
| `MFA_ENCRYPTION_KEY` | unset (empty = unset) | 32-byte hex key that encrypts MFA secrets at rest |
| `REQUIRE_E2EE_SETUP` | `false` | Require users to set up end-to-end encryption. No effect in v1.0: the feature is turned off in the clients |
| `BLOCK_CHECK_FAIL_OPEN` | `false` | Allow DMs/calls when the Valkey block check fails (default fail-closed) |
| `COOKIE_SECURE` | `true` in release builds | `Secure` flag on the refresh cookie; with it the cookie is named `__Secure-kaiku_refresh` (without it, for local development only, `kaiku_refresh`) |
| `COOKIE_DOMAIN` | unset | Domain of the refresh cookie |
| `COOKIE_SAMESITE` | `lax` | `lax`, `strict` or `none`; `none` requires `COOKIE_SECURE=true`. The refresh cookie is always `SameSite=Strict` |
| `OIDC_ISSUER_URL` | unset (empty = unset) | OIDC provider issuer URL (seeds an OIDC provider) |
| `OIDC_CLIENT_ID` | unset (empty = unset) | OIDC client ID |
| `OIDC_CLIENT_SECRET` | unset (empty = unset) | OIDC client secret |
| `PUBLIC_URL` | **required**; the server does not start without it | The public `https://` address users open, e.g. `https://chat.example.com` (one trailing slash is ignored; no path, query, user name or IP address; `http://` only for `localhost`). Sign-in confirmations from key phones and passkeys are bound to this origin: **changing the domain later invalidates every key phone and passkey**, and users must set them up again. Every OIDC sign-in and account link returns from the provider to `$PUBLIC_URL/auth/oidc/callback`; register exactly that URL as the redirect URI at your identity provider. Passkeys are bound to its host name (the passkey RP ID); see [Passkeys](../ops/passkeys.md) before changing your domain, and the [v1.0 login admin guide](../features/login/admin-guide.md#3-configuration) for every login setting |
| `PASSKEY_ALLOW_RP_ID_CHANGE` | unset | The new host name after a domain change, e.g. `talk.example.org`. Passkeys are bound to the host of `PUBLIC_URL`; when it changes while passkeys exist, the server refuses to start and names the old and the new host. Setting this to the new host revokes every passkey (their sessions end) and starts; users then sign in another way and add new passkeys. A value for another host has no effect. Remove it again after the move |
| `PASSKEY_ANDROID_APP_IDS` | unset (`io.wolftown.kaiku,io.wolftown.kaiku.simple`) | Comma list of the Android package names that may use passkeys on this server (published in `/.well-known/assetlinks.json`). `none` turns passkeys in the Android app off. Ids without signing certificates use the official release certificate |
| `PASSKEY_ANDROID_CERT_SHA256` | unset (the official release certificate) | Comma list of the SHA-256 digests of the APK signing certificates, in hex with or without colons, any case (as printed by `apksigner verify --print-certs` or `keytool -printcert -jarfile`). Set it for self-built APKs. `none` turns passkeys in the Android app off; a malformed digest, or certificates with `PASSKEY_ANDROID_APP_IDS=none`, refuses startup |
| `AUTH_HMAC_KEY` | unset (derived from `JWT_PRIVATE_KEY`) | 64 hex characters (`openssl rand -hex 32`). Server key for the keyed hashes of sign-in codes, setup links and other short-lived secrets; they are never stored in plain. Unset derives it from the JWT signing key with HKDF. Changing either key voids open sign-ins, phone setups and account requests (they answer as unknown) **and ends every recovery code**: codes are bound to this key, so with `AUTH_HMAC_KEY` unset, replacing the JWT signing key ends them too. Settings still counts the old codes after that, so tell people to create new ones there. Set it to keep the codes when you replace the JWT key later; anything other than 64 hex characters refuses startup |
| `AUTH_KDF_CONCURRENCY` | `4` | How many passwords and bot tokens the server checks or hashes at a time, from `1` to `64`; each uses 19 MiB of memory (4 = 76 MiB); this holds for passwords and tokens Kaiku stored itself, a stored hash from elsewhere may ask for up to 64 MiB. Starting a recovery or "Secure my account" uses at most half of the places, so sign-in keeps the rest; with `1` both share the one place. When all are taken, a few requests wait up to 2 seconds; the others get `503` `SERVICE_UNAVAILABLE` with `Retry-After: 2`. Any other value stops the server at startup |
| `SMTP_HOST` | unset (empty = unset) | SMTP server for outgoing mail |
| `SMTP_PORT` | `587` | SMTP port |
| `SMTP_USERNAME` | unset (empty = unset) | SMTP username |
| `SMTP_PASSWORD` | unset (empty = unset) | SMTP password |
| `SMTP_FROM` | unset (empty = unset) | Sender address of outgoing mail |
| `SMTP_TLS` | `starttls` | SMTP TLS mode |

## Storage

| Variable | Required / default | Purpose |
|----------|--------------------|---------|
| `S3_ENDPOINT` | unset (empty = unset) | S3-compatible endpoint (for example MinIO) |
| `S3_BUCKET` | `voicechat` | Bucket for uploads |
| `S3_PUBLIC_URL` | unset (empty = unset) | Address at which browsers and apps can reach the storage. When set, links to attachments are presigned URLs at this address. When unset and `S3_ENDPOINT` is set (the bundled storage), links are short-lived signed links to the Kaiku server (at `PUBLIC_URL`), which passes the file on. With an external provider (Cloudflare R2, Backblaze B2) set it to the same address as `S3_ENDPOINT`, or every file goes through the Kaiku server. Without `S3_ENDPOINT` (AWS S3) links are presigned AWS URLs |
| `S3_PRESIGN_EXPIRY` | `300` | Lifetime of a file link in seconds (1 second to 7 days, empty = default). A link keeps working until it expires, even if the viewer has lost access meanwhile, and a link straight to the storage also after the message was deleted; keep it short |
| `AWS_ACCESS_KEY_ID` | unset (empty = unset) | S3 access key |
| `AWS_SECRET_ACCESS_KEY` | unset (empty = unset) | S3 secret key |
| `ALLOWED_MIME_TYPES` | unset (server default) | Comma-separated list of accepted upload MIME types |
| `MAX_UPLOAD_SIZE` | `52428800` (50 MiB) | Maximum upload size in bytes |
| `MAX_AVATAR_SIZE` | `5242880` (5 MiB) | Maximum avatar size in bytes |
| `MAX_EMOJI_SIZE` | `262144` (256 KiB) | Maximum custom emoji size in bytes |

## Voice

| Variable | Required / default | Purpose |
|----------|--------------------|---------|
| `STUN_SERVER` | `stun:stun.l.google.com:19302` | STUN server given to clients. Point it at your own coturn when you run TURN. The voice server itself uses no STUN or TURN: it offers host candidates only (with `PUBLIC_IP` mapped onto them) |
| `TURN_SERVER` | unset | TURN server URL(s) given to clients. Several URLs are separated by commas, e.g. `turn:turn.example.com:3478,turn:turn.example.com:3478?transport=tcp,turns:turn.example.com:443?transport=tcp` for clients in networks without UDP; one URL keeps working. Every entry must start with `turn:` or `turns:`, otherwise the server refuses to start. All URLs share one set of credentials |
| `TURN_USERNAME` | unset | Static TURN username |
| `TURN_CREDENTIAL` | unset | Static TURN credential |
| `TURN_SHARED_SECRET` | unset | Shared secret for time-limited TURN credentials (coturn `use-auth-secret`) |
| `TURN_CREDENTIAL_TTL` | `3600` | Lifetime of generated TURN credentials in seconds |
| `VOICE_UDP_PORT_MIN` | unset (ephemeral ports) | Lowest UDP port the voice SFU may use for peer connections. Must be set together with `VOICE_UDP_PORT_MAX`; the server refuses to start if only one is set or if min > max. Open/forward this UDP range in your firewall. The shipped compose file sets it from `RTP_PORT_MIN` (default `10000`) |
| `VOICE_UDP_PORT_MAX` | unset (ephemeral ports) | Highest UDP port of the range. Each port in the range serves peer connections. Size it generously: each participant uses two peer connections (publisher and subscriber), and the ICE stack binds one UDP socket per usable local interface address (IPv4/IPv6; more under hostNetwork) per connection. The server gathers host candidates only (no STUN/TURN on its side), so there is no second socket per connection. You need at least 2 × concurrent participants × local addresses, plus headroom. Example: 10 participants on a host with 2 addresses need at least 40 ports; 100 is a sensible choice. If the range is too small, joining voice fails under load. Ports must be 1-65535. The shipped compose file sets it from `RTP_PORT_MAX` (default `10100`) |
| `VOICE_ICE_INTERFACES` | unset (all interfaces) | Comma-separated list of network interface names allowed for voice ICE candidates (e.g. the public interface, `eth0`). Names are exact and case-sensitive; a name that matches no interface on the host means no ICE candidates, so voice will fail (a warning is logged at startup). Other interfaces (VPN, container bridges) are not advertised to clients, and filtering also reduces the number of ports consumed from the `VOICE_UDP_PORT_MIN`-`VOICE_UDP_PORT_MAX` range |
| `VOICE_ADVERTISE_ADDRESSES` | unset | Comma-separated IP addresses and host names (no scheme, no port) that clients are told in addition to the server's own addresses, with the same port numbers. For a server that is reached under several addresses, such as one at home: its name from outside, its address in the home network from inside (`chat.example.com,192.168.1.20`). A name is looked up for every connection, so a changing public address needs no restart; it must lead to the server itself, not to a proxy service in front of it. Works with and without `PUBLIC_IP`. An address is only used for a family the server has candidates of. Everybody who joins voice can see these addresses. An invalid entry fails startup |
| `VOICE_ICE_IP_FAMILY` | `both` | IP family for voice ICE candidates: `v4`, `v6` or `both` (case-insensitive). Invalid values fail startup. Restricting the family also reduces ports consumed from the UDP range. If `PUBLIC_IP` is of the excluded family it is ignored (a warning is logged) |

## Push notifications (FCM)

Android push notifications can go through Firebase Cloud Messaging (FCM HTTP v1). Without a
service account, FCM is off and UnifiedPush keeps working. When FCM is on, the server needs
outbound HTTPS to `oauth2.googleapis.com` and `fcm.googleapis.com`. If both variables are set,
or the key is invalid (not JSON, a `token_uri` other than `https://oauth2.googleapis.com/token`,
a `private_key` that is not an RSA private key, or a `project_id` that is not a valid Google Cloud project id), the server refuses to start.

| Variable | Required / default | Purpose |
|----------|--------------------|---------|
| `FCM_SERVICE_ACCOUNT_FILE` | unset (empty = unset) | Path to the Google service-account JSON key for the Firebase project. Preferred, e.g. a Kubernetes secret mounted as a file |
| `FCM_SERVICE_ACCOUNT_JSON` | unset (empty = unset) | The same service-account JSON key, inline. Use only one of the two variables |

## Observability

| Variable | Required / default | Purpose |
|----------|--------------------|---------|
| `OBSERVABILITY_ENABLED` | `false` | Enable OpenTelemetry traces and metrics export |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | `http://localhost:4317` | OTLP collector endpoint |
| `OTEL_SERVICE_NAME` | `vc-server` | Service name reported in telemetry |
| `OTEL_TRACES_SAMPLER_ARG` | `0.1` | Trace sampling ratio (0.0 to 1.0) |
| `RUST_LOG` | `vc_server=info` | Log filter |
| `GRAFANA_URL` | unset (empty = unset) | Grafana URL shown in the admin UI |
| `TEMPO_URL` | unset (empty = unset) | Tempo URL |
| `LOKI_URL` | unset (empty = unset) | Loki URL |
| `PROMETHEUS_URL` | unset (empty = unset) | Prometheus URL |

Down to `debug` the server logs the path of a request, never its query. At `trace` the server's own log
also has the query (`url.query` of the OpenTelemetry request span), which for a returning provider
sign-in contains one-time values, so do not use `trace` in normal operation. Exported traces never
carry a request's query.

## Other variables

These are read outside `server/src/config.rs`:

| Variable | Default | Read in | Purpose |
|----------|---------|---------|---------|
| `AWS_REGION` | `us-east-1` | `chat/s3.rs` | S3 region |
| `DEPLOYMENT_ENVIRONMENT` | `local` | `observability/` | Environment label on telemetry |
| `RATE_LIMIT_TRUSTED_PROXIES` | unset (trust none) | `ratelimit/config.rs` | Comma-separated CIDRs or bare IPs of reverse proxies whose `X-Forwarded-For` / `X-Real-IP` headers are trusted for rate limiting, e.g. `10.42.0.0/16` (k3s pod network) or your compose network subnet. Requests from other peers use the peer address. Invalid entries are skipped with a startup warning |
| `RATE_LIMIT_TRUST_PROXY` | - | `ratelimit/config.rs` | **Deprecated, ignored.** Setting it to `true` logs a startup warning and trusts nothing; set `RATE_LIMIT_TRUSTED_PROXIES` instead |
| `RATE_LIMIT_*` | see [rate-limiting.md](rate-limiting.md) | `ratelimit/config.rs` | Rate limiting |

