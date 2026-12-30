# <span style="color: #88C0D0;">Deploying Your Pack (Self-Hosting Kaiku)</span>

> [!WARNING]  
> **Early version:** the Docker Compose setup below works and is meant for people who are at home on a command line. Expect changes between release candidates, read the changelog before you update, and keep backups.

Kaiku was built from day one to reject corporate data harvesting. Self-hosting is not a second-class feature; it is the **primary** way Kaiku is meant to be experienced. 

**New here? Start with [Your own server, step by step](ops/own-server.md).** This page is the reference behind it.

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
- **Running the server:** [Your own server, step by step](ops/own-server.md), [Deployment](ops/deployment.md), [Web client](ops/web-client.md),
  [Environment variables](configuration/environment.md), [Rate limiting](configuration/rate-limiting.md),
  [Android push](android-push.md), [Observability runbook](ops/observability-runbook.md).
- **Features:** [Channel permissions](features/channel-permissions.md),
  [Incoming webhooks](features/incoming-webhooks.md).

## <span style="color: #88C0D0;">First run: the first account</span>

A new server starts with registration **closed**, and its first account needs a one-time
**server setup code**. Whoever creates the first account becomes the server's admin, so the code
makes sure that this is you. (It is not the setup code that sets up a phone.)

> [!WARNING]
> Anyone who can read the server's output during the first run can create the admin account with
> the code: typically everyone in the container runtime's group (`docker`), a log collector that
> ships container output, or a hosting panel that shows it. Create the first account right after
> the first start.

1. Start the server. While it has no account, it writes one line to its standard output (a JSON
   line at level WARN, whatever `RUST_LOG` says):

   ```text
   First account: enter the server setup code ABCD-EFGH-JKLM-NPQR-STUV (valid until 2026-12-01 18:00 UTC; new code: kaiku-admin setup-code)
   ```

   Read the last one with `docker compose logs server | grep "server setup code" | tail -n 1`,
   or run `docker compose exec server kaiku-admin setup-code` for a new one. Only the **newest**
   code is valid, whether it came from the server's output or from `kaiku-admin`. A code made with
   `kaiku-admin` never appears in the server's output, so after running it the last line in the
   output is no longer valid. A server without account writes one line at each start and one per
   day (when the previous code expires). After starts that overlap (several instances, or a restart
   loop), the last line need not be the newest code: run `kaiku-admin setup-code`.
2. Open `PUBLIC_URL` in a browser with the current web client and choose **Register**. The page
   shows a **Server setup code** field. Enter the code (case, spaces and dashes do not matter), a
   user name and a password. Use the browser for this account: there you can add a
   passkey directly (the desktop app registers too, but then needs a phone as the key; the
   Android app cannot create the first account).
3. **Within 30 minutes**, add a passkey or a key phone to the new account (the page leads you).
   If you do not, the account is removed again (like every new account that binds nothing in
   30 minutes); the server then has no account, and within a minute it writes a new
   `First account:` line with a new code (or run `kaiku-admin setup-code`). Start again at step 2.
   If the registration policy is already `open` (a server that was set up before keeps its policy)
   and someone else registered in the meantime and has set up their account, the server keeps that
   account and is left without an admin; no new code is made. Finish the first account's set-up before you open registration.
   A passkey only works at the address in `PUBLIC_URL` (https, or `http://localhost` on the server
   itself); a browser refuses it at another address such as `http://192.168.1.20:8080`. Open
   `PUBLIC_URL` instead, or choose **Use the Kaiku app on your phone** to make your phone the key.
4. Sign in. The set-up wizard asks for the server name and the registration policy; **Closed** is
   the default and recommended: you add family members yourself
   ([creating accounts](ops/creating-accounts.md)). To open registration here, sign in with a
   passkey; a PC sign-in confirmed with a phone is limited to chat and can only choose **Closed**.

The code is valid for 24 hours and works once. Every start of the server replaces it, the server
makes a new one whenever it has no account and no valid code, and
`docker compose exec server kaiku-admin setup-code` prints a new one at any time (the running server
accepts it at once). Once the server has an account of a person (bots do not count), no code is
made and none is needed. The code also works when local accounts are switched off in the server
settings; after the first admin exists, set the server up as you want. A first sign-in through
single sign-on never creates the first account and never makes anyone an admin. See the
[admin guide](features/login/admin-guide.md#a-new-server-the-first-account) for details and
troubleshooting.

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

**Memory for sign-in:** checking a password needs 19 MiB for a moment. The server runs a fixed number
of these checks at a time, so they use at most `AUTH_KDF_CONCURRENCY × 19 MiB` (76 MiB with the
default of 4), however many people sign in at once. This holds for passwords and tokens that Kaiku
stored itself; a password hash brought in from elsewhere may need up to 64 MiB while it is checked.
Starting a recovery or "Secure my account" uses at most half of the places; with
`AUTH_KDF_CONCURRENCY=1` it shares the one place with sign-in. The image also sets `MALLOC_MMAP_THRESHOLD_`, so
other large blocks go back to the system right after use; set it yourself if you run the server
without the image.

---

## <span style="color: #88C0D0;">Deployment Scenarios</span>

### 1. The "Lone Wolf" (Docker Compose)
The fastest way to get a node online: `infra/compose/docker-compose.yml` starts the server, the web client, Caddy, PostgreSQL, Valkey, coturn and RustFS with one command. Follow [Your own server, step by step](ops/own-server.md); the [Deployment guide](ops/deployment.md) has the same by hand and every setting. You choose the release with `KAIKU_VERSION`; release candidates are published only under their version, and the desktop app does not update itself to a release candidate (install the newer version by hand).

### 2. The "Esports Org" (Kubernetes, coming soon)
For massive communities. Detailed Helm charts and documentation for deploying scalable replicas of the Signaling server behind a load balancer, with dedicated external TURN clusters.

> **Run exactly one server process.** Voice rooms, connection limits and
> access changes on open connections are kept inside the server process, and
> a starting server resets the screen-share slot counters in Valkey. On
> Kubernetes use one replica with the `Recreate` deployment strategy (not
> `RollingUpdate`, which starts the new pod while the old one still serves).
> On stop the server closes every WebSocket with code 1012 and clients
> reconnect on their own; give the container at least 10 seconds to stop.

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
TURN_SERVER=turn:<your-domain>:3478,turn:<your-domain>:3478?transport=tcp
TURN_SHARED_SECRET=<random 32+ byte hex>   # coturn use-auth-secret mode
```

`TURN_SERVER` takes several URLs separated by commas. The second one above
reaches the same coturn over TCP, for clients in networks that block UDP
(hotels, schools, offices): they talk to coturn over TCP, and coturn passes the
media on to the voice server over UDP. This works in the web client and the
Android app; the desktop app only uses the UDP URL so far. The voice server
itself never uses STUN or TURN; only clients do.

`infra/scripts/setup.sh --public-ip <address>` does this for a new installation.
Without a fixed public address it leaves the TURN server out
(`COTURN_REPLICAS=0`): voice works without it, except for clients in networks
that block UDP. If you configure TURN but leave STUN on Google, the server logs
a startup **warning** flagging the leak.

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
  (typical for base64) break the URL. `setup.sh` generates a hex password.
- **Valkey must allow scripts.** The rate limiter loads Lua scripts at start
  and runs them: the server's Valkey user needs `SCRIPT LOAD` and `EVALSHA`
  (and they must not be renamed or disabled). The bundled Valkey allows them.
  A proxy or managed service without script support is not supported with
  rate limiting on; the server does not start there.
- **Trusted proxies.** The server trusts forwarded client addresses only from
  the compose network (`RATE_LIMIT_TRUSTED_PROXIES`, derived from
  `KAIKU_NET_SUBNET`).
- **`KAIKU_NET_SUBNET`** (default `172.31.250.0/24`): subnet of the compose
  application network. Change it if it collides with a LAN, VPN or other
  Docker network on the host.
- **`PUBLIC_IP`**: set it to the host's public address. The voice server
  advertises it in its ICE candidates, and the TURN server no longer relays to
  private addresses, so voice relies on it. When the address changes, or for a
  server in your home network, use `VOICE_ADVERTISE_ADDRESSES` instead: it takes
  the domain name and the address in the home network.
- **Voice UDP range** (`RTP_PORT_MIN`-`RTP_PORT_MAX`, default `10000`-`10100`):
  compose publishes this range and passes the same values to the server as
  `VOICE_UDP_PORT_MIN`/`VOICE_UDP_PORT_MAX`, so voice media binds only inside
  it. Forward exactly this UDP range 1:1 (same port numbers) on your router
  and firewall. Size it for at least 2 x concurrent voice participants x
  local addresses of the host, plus headroom (the server gathers host
  candidates only: one port per peer connection and local address); see
  [environment variables](configuration/environment.md).
- **Isolated TURN server.** `coturn` runs on its own `turn` network, cannot
  reach the application services, and refuses to relay to private, loopback,
  link-local and multicast addresses.

**No TCP on the far side of the relay.** coturn runs with `--no-tcp-relay`: from
coturn to the voice server media goes over UDP only, which is all Kaiku needs.
Clients may talk to coturn over UDP or TCP (port 3478). Networks that block
outgoing UDP therefore work in the web client and the Android app as long as
`TURN_SERVER` contains the `?transport=tcp` URL and the network lets TCP port
3478 through.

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
4. **Voice needs `PUBLIC_IP`** (the host's public address) or
   `VOICE_ADVERTISE_ADDRESSES`.
5. **Voice in networks without UDP.** Add the TCP address of your coturn to
   `TURN_SERVER`: `turn:<your-domain>:3478,turn:<your-domain>:3478?transport=tcp`.
   With only the first one, clients in networks that block UDP get no voice.
6. **Rate-limit proxy setting.** Remove `RATE_LIMIT_TRUST_PROXY` from `.env`;
   it is replaced by `RATE_LIMIT_TRUSTED_PROXIES`, which the compose file now
   sets from `KAIKU_NET_SUBNET`.
7. **The server no longer starts without its rate limiter.** With rate
   limiting on (the default), a server whose limiter cannot load its scripts
   into Valkey now exits at start, before it changes the database. Check
   before upgrading, in this order:

   1. Run `infra/scripts/upgrade-preflight.sh` (bundled compose file). Its
      check 8 reads the log of the server's last start (from the last
      `Starting Kaiku Server` line on) and tests script loading on the
      Valkey container as its default user, the one the compose file gives
      the server. It passes when the last start shows the limiter loaded
      and the test works, or shows rate limiting switched off (then it runs
      no test). It passes with a warning when the log no longer reaches back
      to the last start but the test works, and when the last start loaded
      the limiter but the default user is refused (no permission, no or a
      wrong password; the server may use another Valkey user: test as that
      one). Any other refusal of the test is a failure. When it cannot run
      the test, it does not report the limiter as checked. A refused start
      logged after the last `Starting Kaiku Server` line is a failure. With
      `RUST_LOG` above `info` the server writes no such line: the check then
      reads from the last start line it finds, if any, and a start without
      one is not seen. When the log has no start line at all, the check
      warns when its live test works and fails otherwise.
   2. With a Valkey of your own, or a restricted Valkey user for the server,
      test by hand as that user: `valkey-cli SCRIPT LOAD "return 1"` must
      print a hash. The log only shows the state at the last start; a Valkey
      changed since then (its users, renamed commands, another image or
      configuration) is only seen by this test.

   `Rate limiter initialization failed` or `the server does not start: rate
   limiter not loaded` at the last start means the new version will not
   start until Valkey allows the scripts; see the
   [rate-limiting troubleshooting](configuration/rate-limiting.md#the-server-does-not-start).
   If you switched rate
   limiting off, write exactly `RATE_LIMIT_ENABLED=false`: other spellings
   such as `0`, `False` or `no` mean "on".

---
*Documentation to be expanded as the implementation stabilizes.*
