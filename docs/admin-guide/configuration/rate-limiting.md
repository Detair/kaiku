# Rate Limiting

This document describes the rate limiting system used by the Kaiku server to protect against abuse, brute-force attacks, and excessive API usage.

## Overview

The rate limiting system is built on Valkey (a BSD-3-Clause licensed Redis fork) and provides:

- **Category-based limits**: Different rate limits for different types of operations
- **IP-based rate limiting**: For unauthenticated endpoints (login, registration)
- **User-based rate limiting**: For authenticated endpoints (uses user ID)
- **Failed authentication tracking**: Blocks IPs after repeated failed login attempts
- **IPv6 /64 normalization**: Prevents circumvention using multiple IPv6 addresses
- **Valkey outage behavior**: General limits fail open, authentication limits fail closed (see [When Valkey is unavailable](#when-valkey-is-unavailable))

## Configuration

### Environment Variables

| Variable | Default | Description |
|----------|---------|-------------|
| `RATE_LIMIT_ENABLED` | `true` | `false` switches rate limiting off entirely; meant only for tests. Accepted values: `true`, `false`. Any other value (`0`, `False`, `no` …) keeps rate limiting on and is logged as a warning at start |
| `RATE_LIMIT_PREFIX` | `canis:rl` | Prefix for Valkey keys |
| `RATE_LIMIT_FAIL_OPEN` | `false` | Also let authentication-limited requests through while Valkey is unavailable (general limits always fail open). Not recommended: weakens brute-force protection during an outage |
| `RATE_LIMIT_TRUSTED_PROXIES` | unset (trust none) | Comma-separated CIDRs or IPs of reverse proxies whose `X-Forwarded-For` / `X-Real-IP` headers are trusted |
| `RATE_LIMIT_TRUST_PROXY` | - | Deprecated and ignored; use `RATE_LIMIT_TRUSTED_PROXIES` |
| `RATE_LIMIT_ALLOWLIST` | (empty) | Comma-separated list of IPs to bypass rate limiting |

### Per-Category Limits

Each category can be configured using environment variables in the format `requests,window_secs`:

| Variable | Default | Description |
|----------|---------|-------------|
| `RATE_LIMIT_AUTH_LOGIN` | `3,60` | 3 requests per 60 seconds |
| `RATE_LIMIT_AUTH_REGISTER` | `5,60` | 5 requests per 60 seconds |
| `RATE_LIMIT_AUTH_PASSWORD_RESET` | `2,60` | 2 requests per 60 seconds |
| `RATE_LIMIT_AUTH_OTHER` | `40,60` | 40 requests per 60 seconds (token refresh, OIDC authorize, callback and desktop exchange, account linking) |
| `RATE_LIMIT_APPROVAL_LOGIN` | `30,60` | Key-phone approval routes (`/api/approvals/*`), per user |
| `RATE_LIMIT_AUTH_FLOW` | `60,60` | Phone setup (`/auth/enrollments/*`) and phone sign-in (`/auth/device-login*`), per IP; never blocked by failed-login IP blocks |
| `RATE_LIMIT_AUTH_REQUEST_START` | `5,60` | Starting an account recovery or "Secure my account" (`POST /auth/account-requests`), per IP; never blocked by failed-login IP blocks. What a started request needs afterwards counts under `RATE_LIMIT_AUTH_FLOW` |
| `RATE_LIMIT_AUTH_PASSKEY` | `60,60` | Passkeys: sign-in ceremonies, desktop passkey flows (not the ceremony page itself) and their redemption per IP, and the signed-in passkey routes (step-up, adding, renaming, removing) per user; never blocked by failed-login IP blocks, and failed passkey attempts never count towards one |
| `RATE_LIMIT_WRITE` | `30,60` | 30 requests per 60 seconds |
| `RATE_LIMIT_SOCIAL` | `20,60` | 20 requests per 60 seconds |
| `RATE_LIMIT_READ` | `200,60` | 200 requests per 60 seconds |
| `RATE_LIMIT_WS_CONNECT` | `60,60` | 60 new WebSocket connections per 60 seconds per client address. Sized for a restart: every device of a household behind one address (5 people × 3 devices) reconnects at once, maybe twice within the minute; 60 is also twice the open-socket cap per address (`WS_MAX_CONNECTIONS_PER_IP`, 30) |
| `RATE_LIMIT_WS_MESSAGE` | `60,60` | 60 messages per 60 seconds |

### Failed Authentication Tracking

Configure failed auth blocking using the format `max_failures,block_duration_secs,window_secs`:

| Variable | Default | Description |
|----------|---------|-------------|
| `RATE_LIMIT_FAILED_AUTH` | `10,900,300` | 10 failures within 5 minutes triggers a 15-minute block |

A finished password sign-in (confirmed on the phone or with an authenticator
code) clears the count of its address. A right password alone does not.

### Per-account throttling (passwords and codes)

Besides the per-IP limits, every account name has a counter of consecutive
wrong passwords, and every account a counter of wrong authenticator codes at
sign-in (Valkey keys `ratelimit:acct:password:<sha256 of the lower-case
name>` and `ratelimit:acct:totp:<user id>`). Unknown names count like real
ones. From the 5th failure on, the next try waits 30 seconds, doubling with
every further failure up to one hour (429 `TOO_MANY_ATTEMPTS` with
`Retry-After`); a success resets the counter. Every 20th failure the account
and the admins get a "guessing" notice; at 100 the password (or the code) is
throttled, and 100 wrong codes after a correct password also mark that
password as compromised.

Passkey, key-phone (device) and QR sign-ins never consult these counters, and
the per-IP failed-auth block applies only to passwords and codes, so a family
sharing one IP is not locked out of their phones.

## Rate Limit Categories

| Category | Purpose | Default Limit |
|----------|---------|---------------|
| `AuthLogin` | Login attempts | 3 req/60s |
| `AuthRegister` | Registration attempts | 5 req/60s |
| `AuthPasswordReset` | Password reset requests | 2 req/60s |
| `AuthOther` | Token refresh, other auth operations | 20 req/60s |
| `Write` | Create, update, delete operations | 30 req/60s |
| `Social` | Friend requests, invites | 20 req/60s |
| `Read` | Fetching data | 200 req/60s |
| `WsConnect` | WebSocket connection attempts | 60 req/60s |
| `WsMessage` | WebSocket message rate | 60 req/60s |
| `FailedAuth` | Failed login tracking | 10 failures -> 15 min block |

## Usage

### Importing the Middleware

```rust
use axum::middleware::from_fn_with_state;
use axum::middleware::from_fn;
use crate::ratelimit::{
    rate_limit_by_ip,
    rate_limit_by_user,
    with_category,
    check_ip_not_blocked,
    RateLimitCategory,
};
```

### Unauthenticated Routes (IP-based)

For login, registration, and password reset endpoints:

```rust
Router::new()
    .route("/login", post(login_handler))
    // 1. Rate limit by IP
    .layer(from_fn_with_state(state.clone(), rate_limit_by_ip))
    // 2. Set the rate limit category
    .layer(from_fn(with_category(RateLimitCategory::AuthLogin)))
    // 3. Check if IP is blocked (for login endpoints)
    .layer(from_fn_with_state(state.clone(), check_ip_not_blocked))
```

**Important**: Layers are applied in reverse order (bottom to top). The request flows:
1. `check_ip_not_blocked` - Rejects blocked IPs immediately
2. `with_category` - Sets the rate limit category for the request
3. `rate_limit_by_ip` - Checks and enforces the rate limit

### Authenticated Routes (User-based)

For API endpoints that require authentication:

```rust
Router::new()
    .route("/messages", post(create_message))
    // Rate limit by user ID
    .layer(from_fn_with_state(state.clone(), rate_limit_by_user))
    // Set the rate limit category
    .layer(from_fn(with_category(RateLimitCategory::Write)))
```

If the user is not authenticated, `rate_limit_by_user` falls back to IP-based rate limiting.

### Recording Failed Authentication

When a login attempt fails, record it to track repeated failures:

```rust
if let Some(ref rate_limiter) = state.rate_limiter {
    let _ = rate_limiter.record_failed_auth(&normalized_ip).await;
}
```

### Clearing Failed Auth on Success

When a user successfully authenticates, clear their failure counter:

```rust
if let Some(ref rate_limiter) = state.rate_limiter {
    let _ = rate_limiter.clear_failed_auth(&normalized_ip).await;
}
```

## HTTP Response Headers

When rate limited, the server returns:

- **Status**: `429 Too Many Requests`
- **Header**: `Retry-After: <seconds>`
- **Body**:
```json
{
  "error": "RATE_LIMITED",
  "message": "Too many requests. Wait 45 seconds.",
  "retry_after": 45,
  "limit": 3,
  "remaining": 0
}
```

The key-phone, account-request and passkey routes (`RATE_LIMIT_APPROVAL_LOGIN`, `RATE_LIMIT_AUTH_FLOW`, `RATE_LIMIT_AUTH_REQUEST_START`, `RATE_LIMIT_AUTH_PASSKEY`) send the same body
with `"error": "TOO_MANY_ATTEMPTS"`.

For blocked IPs:
```json
{
  "error": "IP_BLOCKED",
  "message": "IP blocked. Wait 900 seconds.",
  "retry_after": 900,
  "limit": 0,
  "remaining": 0
}
```

## IP Address Handling

### Proxy Trust

Forwarded headers are only honored when the direct TCP peer is a proxy you listed in `RATE_LIMIT_TRUSTED_PROXIES` (comma-separated CIDRs or bare IPs). Requests from any other peer use the peer address and their `X-Forwarded-For` / `X-Real-IP` headers are ignored. The default is empty, which trusts nothing.

For a request from a trusted peer, the client IP is determined as follows:
1. All `X-Forwarded-For` values are read right to left; trusted proxy addresses are skipped, and the first untrusted address is the client.
2. If there is no usable `X-Forwarded-For`, `X-Real-IP` is used.
3. Otherwise the direct connection IP is used.

Examples:

```bash
# Docker Compose: the reverse proxy lives in the compose network subnet
# (the shipped compose file derives this from KAIKU_NET_SUBNET)
RATE_LIMIT_TRUSTED_PROXIES=172.31.250.0/24

# Kubernetes (k3s): Traefik runs in the pod CIDR
RATE_LIMIT_TRUSTED_PROXIES=10.42.0.0/16

# A single proxy plus IPv6 loopback
RATE_LIMIT_TRUSTED_PROXIES=192.0.2.10,::1
```

Invalid entries are logged as a warning at startup and skipped. An unparseable `X-Forwarded-For` entry (for example one with a port) ends the right-to-left walk, and the request falls back to `X-Real-IP`, then the peer address.

The list must cover the peer address Kaiku actually sees. In k3s with the bundled svclb and `externalTrafficPolicy: Cluster`, Traefik sees node IPs instead of client IPs, so the client address is lost before it reaches Kaiku; use `externalTrafficPolicy: Local` or configure Traefik's `forwardedHeaders.trustedIPs` accordingly.

**Migration**: `RATE_LIMIT_TRUST_PROXY` is deprecated and no longer has any effect. If it is set to `true` without `RATE_LIMIT_TRUSTED_PROXIES`, the server logs a warning at startup and trusts no proxy, so all clients behind your reverse proxy share the proxy's address for rate limiting until you set the new variable.

### When Valkey is unavailable

A rate limit check that gets no answer from Valkey within `VALKEY_COMMAND_TIMEOUT_MS` (default 3 s) follows a per-category rule:

| Categories | Behavior |
|------------|----------|
| Authentication: `auth_login` (login, QR login redeem), `auth_register`, `auth_pwd_reset`, `auth_other` (token refresh, OIDC, account linking), `approval_login`, `auth_flow`, `auth_request_start`, `auth_passkey`, failed-login IP blocking | **Fail closed**: `503` with `{"error": "SERVICE_UNAVAILABLE"}` |
| Everything else: `write`, `social`, `read`, `search`, `data_governance`, `ws_connect`, `ws_message`, `voice_join`, `webhook_execute` | **Fail open**: the request proceeds without a limit |

`RATE_LIMIT_FAIL_OPEN=true` makes the authentication categories fail open as well. **This is not recommended:** during a Valkey outage it switches off login, registration and password-reset limits and failed-login IP blocking, so brute-force protection is gone until Valkey is back. Only set it if keeping logins possible during an outage matters more to you than that protection.

Each such check increments `kaiku_ratelimit_valkey_unavailable_total` (labels `category`, `outcome` = `fail_open` / `fail_closed`). The server logs one warning per minute at most while the outage lasts.

MFA verification, backup codes, QR login creation and admin elevation have no rate limit of their own. They require a signed-in session, and the session check also fails closed (`503`) while Valkey is unavailable.

### IPv6 Normalization

IPv6 addresses are normalized to their /64 prefix to prevent rate limit circumvention. For example:
- `2001:db8:85a3:1234::1` becomes `2001:db8:85a3:1234::/64`

This ensures that clients cannot bypass rate limits by using multiple addresses within the same /64 allocation.

## Troubleshooting

### The Server Does Not Start

With rate limiting on (the default) the server refuses to start when the rate limiter cannot load its
scripts into Valkey. It checks this before it changes the database, logs an ERROR line
`the server does not start: rate limiter not loaded` and prints `rate limiting is enabled, but the
rate limiter could not load its scripts into Valkey: …` with the cause. Look for:

1. **Valkey not reachable at start**: Valkey stopped or restarted while the server started. Start
   Valkey first (the compose file in `infra/compose/` waits for its health check) and start the server again.
2. **Valkey refuses to load scripts**: the server's Valkey user lacks `SCRIPT LOAD` (ACL), or the command
   is renamed or disabled. Allow it for the server's user. A proxy or managed service without script
   support is not supported with rate limiting on.
3. **An unexpected spelling of `RATE_LIMIT_ENABLED`**: only `false` switches rate limiting off. A value such
   as `0`, `False` or `no` keeps it on; the server logs a warning naming the value, and the start error
   names it too.

`RATE_LIMIT_ENABLED=false` lets the server start without rate limiting; it is meant only for tests.

### A Script Cannot Be Run Later

Loading the scripts (`SCRIPT LOAD`) is checked at start; running them (`EVALSHA`) happens on every
limited request. A Valkey user that may load but not run scripts lets the server start, and then every
check fails like a Valkey outage (see [When Valkey is unavailable](#when-valkey-is-unavailable)):
general limits let requests through, sign-in limits refuse them with 503 unless
`RATE_LIMIT_FAIL_OPEN=true`, and the warnings say so once a minute. Allow `EVALSHA` for the server's
user as well. A Valkey that lost its scripts (restart, `SCRIPT FLUSH`) is fine: the server loads them
again by itself.

### Before Upgrading

Before upgrading from a version that started without its limiter, look at the log of the server's
**last** start (from its last `Starting Kaiku Server` line on):

- `Rate limiter initialized`: the limiter loaded at that start.
- `Rate limiting disabled by configuration`: rate limiting is switched off; the server starts as before.
- `Rate limiter initialization failed` (earlier versions) or `the server does not start: rate limiter not
  loaded`: that server runs without per-address limits, or did not start; the new version will not start
  until Valkey allows the scripts.
- None of these (the log no longer reaches back to that start): the log cannot tell.

The log only shows the state at that start. If Valkey was changed since then (its users, renamed
commands, another image or configuration), test now as the server's Valkey user:
`valkey-cli SCRIPT LOAD "return 1"` must print a hash. `infra/scripts/upgrade-preflight.sh` does both for
the bundled compose file: it reads the last start from the log and runs that test on the Valkey container
as its default user, the one the compose file gives the server. It cannot know about another, restricted
Valkey user: after a logged success, a test refused for the default user (no permission, no or a wrong
password) is a warning that tells you to test as the server's user, not a failure; any other refusal,
such as an unknown or disabled command, is a failure. It does not report the limiter as checked when it cannot run
that test. With a Valkey of
your own, test by hand as the server's user.

### Rate Limiting Not Working

1. **Check if enabled**: Verify `RATE_LIMIT_ENABLED` is not set to `false`
2. **Check Valkey connection**: Ensure Valkey is running and accessible
3. **Check Valkey**: While Valkey is unavailable, general limits are not enforced (and authentication limits are not enforced either if `RATE_LIMIT_FAIL_OPEN=true`); watch `kaiku_ratelimit_valkey_unavailable_total`

### Too Many False Positives

1. **Increase limits**: Adjust the relevant `RATE_LIMIT_*` environment variable
2. **Check IPv6 normalization**: Multiple users behind the same IPv6 /64 share limits
3. **Add allowlist**: Add trusted IPs to `RATE_LIMIT_ALLOWLIST`

### Users Getting Blocked Unexpectedly

1. **Check failed auth settings**: The `RATE_LIMIT_FAILED_AUTH` may be too aggressive
2. **Review block duration**: Default is 15 minutes (900 seconds)
3. **Check logs**: Look for `"IP blocked due to repeated auth failures"` messages

### Debugging Rate Limits

Enable debug logging to see rate limit checks:

```bash
RUST_LOG=canis::ratelimit=debug cargo run
```

This will show:
- Rate limit checks with category and identifier
- Allowlist bypasses
- Rate limit exceeded events
- IP blocks

## Valkey Keys

The rate limiter uses these Valkey key patterns:

| Pattern | Purpose | TTL |
|---------|---------|-----|
| `{prefix}:{category}:{identifier}` | Rate limit counter | Window duration |
| `{prefix}:failed_auth:{ip}` | Failed auth counter | 5 minutes (default) |
| `{prefix}:blocked:{ip}` | IP block flag | 15 minutes (default) |

Default prefix is `canis:rl`, so a typical key might be:
- `canis:rl:auth_login:192.168.1.100`
- `canis:rl:blocked:192.168.1.100`

## Adding Rate Limiting to New Routes

1. **Choose a category**: Select an existing `RateLimitCategory` or add a new one
2. **Decide IP vs User**: Use `rate_limit_by_ip` for unauthenticated, `rate_limit_by_user` for authenticated
3. **Apply layers in correct order**: Category layer first (applied last), rate limit layer last (applied first)
4. **Add IP block check**: For authentication endpoints, add `check_ip_not_blocked`

Example for a new social endpoint:

```rust
// In social/mod.rs
Router::new()
    .route("/friend-request", post(send_friend_request))
    .layer(from_fn_with_state(state.clone(), rate_limit_by_user))
    .layer(from_fn(with_category(RateLimitCategory::Social)))
```

## Architecture

```mermaid
flowchart TD
    Req[Request] --> CheckIP[check_ip_blocked]
    
    CheckIP -- Rejects if IP in block list --> ErrorBlocked(Blocked)
    CheckIP --> WithCat[with_category]
    
    WithCat -- Sets RateLimitCategory in extensions --> RateLimit[rate_limit_by_ip or rate_limit_by_user]
    
    RateLimit -- Checks limit, increments counter --> Handler[Handler]
    RateLimit -- Rejects if over limit --> ErrorLimit(Rate Limited)
```
