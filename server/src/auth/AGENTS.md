<!-- Parent: ../../AGENTS.md -->

# Auth Module

**SECURITY CRITICAL** — Authentication, session management, OIDC/SSO, MFA, and password hashing.

## Purpose

- Local authentication (username/password registration and login)
- JWT-based session management (access + refresh tokens)
- OpenID Connect (OIDC) integration for SSO
- Multi-factor authentication (TOTP)
- Password hashing with Argon2id
- Authentication middleware for protected routes

## Key Files

- `mod.rs` — Router setup with rate limiting per category
- `register.rs` — Registration handler (transactional). While the server has no account of a person (system account and bots do not count), the first registration needs the one-time server setup code (`crate::setup::code`, keyed hash, 24 h, cleared in the same transaction) whatever the policy and the local-accounts switch, and becomes admin; the minute sweep makes a new code whenever there is no account and no valid code; one answer `SETUP_CODE_REQUIRED` for missing/wrong/expired. Every other registration reads the switch and the policy again in its own transaction (`FOR SHARE`). OIDC (`login.rs`) never creates an account.
- `login.rs` — Login, logout, OIDC handlers
- `mfa.rs` — MFA setup/verify/disable, backup codes, QR login handlers
- `sessions.rs` — Session listing and revocation handlers
- `identities.rs` — Linked external (OIDC) identities: list, start and finish a link, unlink
- `profile.rs` — Profile read/update, avatar upload, password change handlers
- `helpers.rs` — Shared helpers (token extraction, user-agent parsing)
- `jwt.rs` — JWT token creation, validation, and claims parsing
- `middleware.rs` — `require_auth` middleware extracting AuthUser from JWT
- `kdf.rs` — all Argon2id work (passwords, bot tokens) behind one process-wide gate: a fixed number of jobs at a time, reused memory
- `mfa_crypto.rs` — TOTP generation, verification, and QR code creation
- `oidc.rs` — OpenID Connect provider configuration and callback handling
- `error.rs` — AuthError and AuthResult types
- `added_by.rs` — "added through": `AddedBy` (the parent a new key device or passkey records: an `own` set-up's issuer, the producer of a consumed `passkey.add` grant, else `none`; required in `NewPasskey` and written by the one key-device INSERT in `enrollments::finish_done_tx`) and `named_by_removal` (what a removal's notice names: still-active descendants, later ones of unknown origin, the recovery contact and OIDC identities set through its step-up). Naming only: nothing is revoked because of the link. Every new statement that creates an `approval_devices` or `passkeys` row must write `added_by_type` (pinned by `added_through::every_enrolled_authenticator_has_a_parent`).
- `session_issue.rs` — `issue_session_tx`: every new session (account lock, session limit, absolute cap by client class); device-key sign-in lives in `crate::approvals::device_login`
- `../cli/` + `../bin/kaiku_admin.rs` — `kaiku-admin` host CLI (enrol a key phone, remove devices, end sessions; audit rows with the system account as actor)

## For AI Agents

**SECURITY CRITICAL MODULE**: Every change must be reviewed with Faramir mindset. Never skip validation, never weaken crypto parameters, never leak tokens in logs.

### Tokens and sessions

- **Signing:** EdDSA (Ed25519) only, keys `JWT_PRIVATE_KEY` / `JWT_PUBLIC_KEY` (base64-encoded PEM).
- **Lifetimes:** access 900 s (`JWT_ACCESS_EXPIRY`); refresh 604800 s (`JWT_REFRESH_EXPIRY`), sliding on every rotation and capped by the session's absolute limit (web 30 d, desktop and Android 90 d).
- **Claims** (`jwt::Claims`): `sub`, `exp`, `iat`, `typ` (`access` | `refresh`), `sid`; access tokens add `assurance` (display only); refresh tokens add `jti` and `gen`.
- **An access token is not enough:** `require_auth` validates it (`jwt::validate_access_token`) and then the `sessions` row (`session_check::check_claims`, see "Session check" below).
- **Refresh** (`refresh.rs`): rotates the row in place (`sid` stays, `gen` + 1). Presenting an older token ends the session (`SESSION_REUSED`); the previous token presented again within 120 s (a lost response) gets the identical successor, in at most 5 consecutive generations (`refresh_retry_streak`); one more is reuse.
- **Storage, server:** only the SHA-256 of the refresh token (`helpers::hash_token`).
- **Storage, web:** access token in memory; refresh token in the cookie `__Secure-kaiku_refresh` (`HttpOnly`, `Secure`, `SameSite=Strict`, `Path=/auth`; no prefix without `COOKIE_SECURE`).
- **Native clients** (no `Origin` header, or a Tauri origin) get the refresh token in the response body; the desktop app keeps it in the OS keyring.

### Password Security

**Hashing**: Argon2id:
```rust
// In kdf.rs, the only file that names Argon2
Argon2::default()  // Argon2id with the crate's default parameters (19 MiB, t=2, p=1)
```

- **Requests** use `kdf::hash`, `kdf::verify` or `kdf::verify_account` (dummy hash when the account has none) with a `Lane`: `Interactive` may use every place (`AUTH_KDF_CONCURRENCY`, default 4), `RequestStart` (starting an account request) at most half. The job runs on the blocking pool in one of as many reused buffers as there are places.
- **Busy:** at most 4 callers per place wait (request starts fill at most half of that queue), each at most 2 s; beyond that `KdfError::Busy` → `AuthError::Busy`, 503 `SERVICE_UNAVAILABLE` with `Retry-After: 2`, the same for every name; nothing counts as a failed sign-in.
- **Place before count:** a route with a per-account counter goes delay check + place (`login::admit_password`) → reserve → check in that `Place`, so a busy answer or a caller that leaves while waiting never touches the counter. `start_recovery` with a password takes the place before the user lookup and the account locks, so busy says nothing about the name or the code. `give_back` is only for a store, database or task error after the reserve.
- **Blocking variants** `hash_password` / `verify_password` skip the gate: only for the host CLI, the dummy hash and tests. `scripts/check_ci_guardrails.py` refuses them and `Argon2` in any other file under `server/src`.

**Timing Attacks**: compare only through `kdf`; never implement custom comparison. Logins for unknown names verify against `DUMMY_PASSWORD_HASH`.

**Password Requirements** (`password_policy.rs`): 8–128 characters, not in the bundled top-100k blocklist, no context words (`kaiku`, username, display name, server name) → 400 `PASSWORD_REJECTED {reason}`. A password is only a first factor (F3); its state and generation live in `factors.rs` (B.1: `active`/`throttled`/`compromised`, a new generation on every replacement, `cascade::on_generation_ended`).

### MFA (TOTP)

**Setup Flow**:
1. `POST /auth/mfa/setup` generates secret, returns QR code data URL
2. User scans QR code in authenticator app
3. `POST /auth/mfa/verify` with first TOTP code enables MFA
4. `mfa_secret` stored encrypted in the users table (`MFA_ENCRYPTION_KEY`, 32 bytes as hex; setup fails without it)

**Sign-in** (v1.0): with `auth_methods_allowed.local` off, `/auth/login` and a bootstrap start with a password answer 403 `AUTH_METHOD_DISABLED` before any counter, place or lookup (`login::require_password_sign_in`); a recovery with the password as second factor stays possible. `/auth/login` never takes the code. A correct password with a second step creates a login attempt (`login_attempts/`, SM1) answered 202 `LoginStep`; the phone confirms it (`login` approval) or the PC sends the code to `/auth/login-attempts/{id}/totp`. `reauth::accept_totp_ctx()` accepts each 30 s step once per account (Valkey replay store); a replay-store failure answers 503.

**Recovery codes** (`recovery_codes.rs`): 10 single-use codes, one generation, stored as a keyed hash (`keyed_hash` with `SecretPurpose::RecoveryCode` over the account id and the 13 canonical characters), so a check is one indexed lookup and needs no password job. A code that cannot be one by its form is refused without that lookup, the same for every account; an unknown name goes through the same lookups as a known one. The codes are bound to `AUTH_HMAC_KEY` (unset: derived from the JWT signing key): another key ends them all; they only start an account request (F6), never sign in. Legacy backup codes are gone (dropped at the upgrade).

### Login attempts and account requests (L1b)

- `login_attempts/`: SM1 (QR, password, OIDC). Lock order: device side accounts → device → session → challenge → attempt; PC side account → attempt. The collection secret (desktop verifier, Android verifier, web cookie `__Secure-kaiku_attempt`) is compared in constant time.
- `registration.rs`: `POST /auth/register` returns a ticket, never a session; nothing bound within 30 min → the account is deleted.
- `account_requests/`: SM3. One open request per account; recorded cancellers (other admins, a contact confirmed one delay period earlier, the account's own strong authenticators) re-checked live; `complete_locked_tx` marks the row `completed` before its effects (their cascades must not void it) and re-checks generations and routes (rule 4). Request client routes need the request secret (`X-Kaiku-Request-Secret` or the request cookie) and state `ready`.
- `owner_rule.rs`: B.2 part 1 / part 2 / contact / admin (and `Cli`) for Cancel and "That wasn't me" (`repudiate.rs`).
- `recovery_contact.rs`, `security_overview.rs` (`GET /api/me/security`, the 30-day `bootstrap_reminder`).

### OIDC Integration

**Providers** live in `oidc_providers` (admin area, or seeded from `OIDC_*`), loaded into `OidcProviderManager`: found by discovery (`issuer_url`) or with manual `OAuth2` addresses (GitHub). A provider with an `issuer_url` is used only through its discovery: when that fails it is not loaded (start → 404 `OIDC_PROVIDER_NOT_FOUND`, callback → `OIDC_EXCHANGE_FAILED`) until a later try works; it never uses manual addresses, neither instead nor for the user info. `ensure_loaded` (start and callback) and `retry_missing` (the provider lists, in the background) try a missing provider again, at most once per 30 s; `reload_changed` (admin area) drops the changed provider when the reload fails. Requests to a provider follow no redirect, time out after 10 s and accept only 2xx. `auth_methods_allowed.oidc` switches all of it; the start **and** the callback read it.

**Flow**:
1. `GET /auth/oidc/authorize/{provider}` stores the encrypted `OidcFlowState` (purpose `Login`, `Link {user_id, session_id}` or `RequestFactor`) under `oidc:state:{sha256(state)}` (10 min, single use, prevents CSRF) and answers the provider URL: a 307 for a browser, JSON `{"url"}` with `?response=json` and for every native start.
2. The IdP always returns to the server's own `GET /auth/oidc/callback` (`{PUBLIC_URL}/auth/oidc/callback`, `Config::public_url`, trailing slash trimmed), also for native apps.
3. The callback consumes the state, checks the switch again, then `OidcProviderManager::identify`: code exchange with PKCE; for a discovery provider the identity is the `sub` of the verified ID token (a missing ID token fails the exchange) and the user info must name the same `sub`; a manual provider has no ID token, its user info names the identity.
4. The result goes back through the flow's own channel (below). **The callback never creates an account, a session or a link.**

**Sign-in**: an identity that resolves to no account → `OIDC_ACCOUNT_NOT_FOUND`, nothing stored. Otherwise the account's second step decides (no second step → the neutral `INVALID_CREDENTIALS`):
- Browser: an `oidc` login attempt bound to the attempt cookie; the popup page posts `{type: "oidc-callback", status, attempt}` (or `{…, status: "error", error}`).
- Desktop (`X-Kaiku-Client: desktop` with `loopback_port`, `callback_path`, `client_challenge`; the header is not in the CORS allow-list, so a page or a clicked link cannot start one): the hand-off page posts `flow_id` + a one-time `code` (or `error`) to the loopback listener (`passkeys::desktop_page::handoff_page`).
- Android (`X-Kaiku-Client: android` with `client_challenge`): `kaiku://auth/callback?code=…` (or `error=`).
- `POST /auth/oidc/desktop/exchange {code, verifier}` (both native apps; `check_ip_not_blocked` + `AuthOther`): `GETDEL` the `OidcHandoffGrant` at `oidc:handoff:{sha256(code)}` (60 s; any try consumes it), S256(verifier) == challenge, ban re-checked, then an `oidc` attempt bound to the same challenge → 202 `LoginStep`, never tokens. Bad code or verifier, a record without an identity, or an identity that is no longer active → 400 `OIDC_HANDOFF_INVALID`; provider sign-in switched off → 403 `AUTH_METHOD_DISABLED`; Valkey down → 503.
- `start_attempt` decides under the account lock, from PostgreSQL and never the manager's copy: the account is not banned, the switch is on and `db::identity_is_active` (still linked, its provider enabled and of the same issuer). Only then does the identity count as used (`last_used_at`).
- **Lock order** of every decision on a provider identity: accounts → session → `auth_methods_allowed` (`get_auth_methods_allowed_shared`) → provider (`find_enabled_oidc_provider_shared`), the last two `FOR SHARE`. Never lock an account or session after them. Unlinking expires the open attempts it finds under the same lock.
- A native start without its parameters, or one with the pre-v1.0 `redirect_uri` → 400 `OIDC_CLIENT_OUTDATED`.

**Request factor** (`account_requests/recovery.rs`): a fresh sign-in (`prompt=login`, `auth_time` ≤ 300 s, ID token required) hands back an `oidc_code`; a stale or unlinked one gets a code that redeems to nothing (no oracle). A start with an `oidc_code` (recovery and bootstrap) checks under the account lock that the switch is on and the identity that signed in (`identity_id` of the grant, not another one of the provider) is active (`recovery::provider_still_signs_in`), else it answers like a wrong factor.

**Linking**: `GET /auth/me/identities/authorize/{provider}` (full session, consumed `identity.link` grant, an admin elevated) starts it. The callback re-checks the starting session for an early answer, stores an `OidcLinkGrant` (user, session, slug, issuer, subject, e-mail) at `oidc:link:{sha256(code)}` for 60 s and hands back only the code: `postMessage {type: "oidc-link-callback", success, provider_slug, link_code}` (same origin) or `?link_code=…` on the desktop's `http://{localhost|127.0.0.1}[:port]/callback?flow=…` address (`oidc::is_loopback_client_redirect`; `flow` is echoed; errors as `?link_error=CODE`). `POST /auth/me/identities/link {code}` (`identities::link_complete`) links: `GETDEL`, the caller must be the grant's user **and session** (else 400 `OIDC_LINK_INVALID`), then under `lock_accounts` → session row, all read after the locks: live and full, not banned, the switch on, the provider enabled with the grant's issuer (else 400 `OIDC_LINK_INVALID`), an admin elevated, insert, `linked_while_elevated`. Already linked to this account → success; linked elsewhere or a second identity of the provider → 409 `IDENTITY_ALREADY_LINKED` (never says whose).

**Identities** (`user_identities`): unique by `(provider_slug, subject, issuer)`, at most one per provider and account. `issuer` = `OidcProviderRow::identity_issuer` (`issuer_url`, with manual addresses `authorization_url token_url userinfo_url` joined by one space). `db::find_linked_identity` matches only the provider's current issuer; a row without one (its provider was gone when the column came) never matches, and blocks nobody from linking the same subject. Rows of another issuer or none stay listed with `active: false` and can be unlinked. Never look an identity up by slug and subject alone. `users.external_id` is only the old primary-identity marker.

**Unlinking** (`DELETE /auth/me/identities/{id}`, full + `identity.unlink`): refused if it is the only login method of a passwordless account (`CANNOT_UNLINK_LAST_IDENTITY`). In the same transaction `cascade::on_provider_unlinked` ends the live sessions whose `auth_methods` contain `oidc` (`factor_ended`) and expires open `oidc` attempts, and open account requests with an `oidc` factor become `void`; the event carries `ended_sessions`.

**Failures** after the state is validated go back to the origin via `flow_failure_response` with a code from `login::FLOW_FAILURE_CODES`, never provider text; an unknown or invalid state → 400, no redirect. New flow kinds extend this one function. Every page and redirect that can carry a code is `no-store`, `no-referrer`.

**Logs**: `oidc_callback` and `login` have no request field in their span (headers, cookies, query and the typed name can hold secrets).

**Security boundary (desktop)**: the design protects against other websites, browser history/sync and other accounts on the network. It does not protect against software already running on the user's own machine: a local process can listen on loopback ports and observe the system browser, which is the accepted boundary for loopback sign-in (RFC 8252). Within it, a code is useless without the app's verifier (sign-in) or its session (link), single use and valid for 60 s.

### Rate Limiting Strategy

**Categories** (strictest to most permissive):
- `AuthLogin`: 3 req/60s per IP by default + IP blocking after failures
- `AuthRegister`: 5 req/60s per IP by default
- `AuthOther`: 40 req/60s per IP by default (refresh, OIDC authorize/callback, native hand-off exchange, identity link start and completion)
- `AuthFlow`: 60 req/60s per IP (phone setup `/auth/enrollments/*`, device-key sign-in `/auth/device-login*`); never behind `check_ip_not_blocked`, 429 `TOO_MANY_ATTEMPTS`
- `AuthRequestStart`: 5 req/60s per IP (`POST /auth/account-requests` only; the routes of a started request stay on `AuthFlow`); never behind `check_ip_not_blocked`, 429 `TOO_MANY_ATTEMPTS`
- `ApprovalLogin`: 30 req/60s per user (`/api/approvals/*`), 429 `TOO_MANY_ATTEMPTS`

**IP Blocking**: `check_ip_not_blocked` middleware reads the `canis:rl:blocked:{ip}` key from Valkey and answers 429 if it exists. Login failures increment `canis:rl:failed_auth:{ip}`; by default 10 failures within 300 s block for 900 s. A successful sign-in never clears the address's count (the tries may have been for other accounts); it ends with its window, a block with its duration. Only the password route is behind it; QR, passkey, device-login, enrolment and attempt routes never are.

**Per account (B.5)**: `ratelimit/account.rs` counts consecutive wrong passwords per account name (unknown names alike) and wrong sign-in codes per account; from the 5th a delay (30 s doubling to 1 h, 429 `TOO_MANY_ATTEMPTS` + `Retry-After`), a `guessing` notice every 20, `throttled` at 100 (100 wrong codes also compromise the attempt's password generation). Strong sign-ins never consult it. **Reserve before check:** every password and TOTP check reserves its try first (`AccountLimiter::reserve` via `login::reserve_password` / `totp_guard::check_reserved`), then settles it (success → `reset_epoch`, failure → the 20/100 effects with the reserved count, re-checked under the account lock against the epoch and count the try was reserved in, a check that never ran → `give_back`); never check first and count afterwards. The TOTP step, the bootstrap code and both recovery factors reserve inside their transaction under the account lock; the bootstrap password is reserved before it. The CLI resets reset the counters before their commit, under the account lock. A failed reset after a success is logged at `warn` (factor, account id), never retried.

### Common Security Mistakes to Avoid

**DO NOT**:
- Log tokens or secrets (use `[REDACTED]` in debug output)
- Return detailed error messages (e.g., "invalid password" vs "invalid credentials")
- Skip HTTPS in production (JWT transmitted in Authorization header, refresh cookie is `Secure`)
- Use `unwrap()` on crypto operations (always handle errors gracefully)
- Implement custom crypto (use vetted crates: `jsonwebtoken`, `argon2`, `totp-rs`)

**DO**:
- Validate all input (username length, email format, password strength)
- Use prepared statements (sqlx already does this)
- Replace the JWT key pair on compromise (invalidates all tokens)
- Audit token expiry changes (longer = more risk)
- Test auth flows with expired/malformed tokens

### Session check (B.4 rev 5)

The committed `sessions` row is the authority for every authenticated request, every WebSocket handshake and re-check, the `?token=` download path, refresh and device-key sign-in.

- **Live** = `ended_at IS NULL AND expires_at > NOW() AND absolute_expires_at > NOW()`, read by primary key (`session_check::load_live`: session, user and ban state in one query, DC6).
- **Order:** the Valkey denylist first (`session_check::denylist`): `Hit` rejects at once; `Miss` and `Unavailable` fall through to the row. A missing, empty or unreachable denylist never makes a session valid.
- **Refusals:** no `sid` claim, no row, not live, another user's session, the system account → 401 `INVALID_TOKEN`; banned → 403 `ACCOUNT_BANNED`.
- **No positive cache** of live sessions. A cache added later must be invalidated synchronously inside the revoking transaction's commit path and needs a security review.
- **WebSocket:** the handshake runs the same check (bounded by the auth timeout; a database error closes 1013 / answers 503); the socket loop re-reads the row every `session_recheck_secs` (≤ 60 s): not live → `error SESSION_REVOKED`, close 1008; database error → close 1013.
- **Assurance** (`full` | `probation`) is stored at creation by `session_issue::issue_session_tx` and never changes. The access JWT's `assurance` claim is for client display only; the server decides from `AuthUser::session` (the row). Sessions from before the upgrade are `probation`, `{legacy}`, web, capped at `created_at + 30 d` (DC3).
- **Creation:** every sign-in path goes through `issue_session_tx` (account row lock, absolute cap by client class — web 30 d, desktop and Android 90 d — `expires_at = min(now + 7 d, absolute)`, `first_activity_at`). IP and User-Agent are stored for display and audit only; there is no GeoIP lookup.
- **Origin** (stored at creation, never changed): `approved_by_type/_id` = the key device that confirmed a probation sign-in (collect passes the attempt's `claimed_by_device`, re-checked active under the account lock; the TOTP step passes none), and `password_generation`/`totp_generation` = the generations the sign-in used (`mint` builds them once for the session and the `sign_in` event). `NULL` approver id with the type set = "some key device" (back-filled sessions). A new sign-in path that a key device confirms or that uses a password or TOTP must pass them, or its sessions survive the revocation or factor change that should end them.

### Session end (C25, B.4 revocation order)

A ban (single or bulk), a single-session revoke, "revoke all other sessions", logout, account deletion (request or admin), a revoked authenticator (its own sessions; a key device also the sessions it confirmed and, if it had ever been active, those whose confirming device is unknown), an unlinked sign-in provider (the sessions that signed in through one, `factor_ended`), an ended password or TOTP generation (the sessions that signed in with it, except owner-rule part 2's acting session when it proved a recovery code (a TOTP proof gives no exception); `factor_ended`) and a completed account request end the affected sessions right away. A password change ends only the sessions of the old password generation; there is no `revoke_others` and no password reset.

- **Account lock first:** every path that ends sessions of an account in a transition (including every logout, `kaiku-admin sessions end` and the session end of an account deletion) takes `lock_accounts` before touching sessions; only refresh (one own session row) does not.
- **API:** `revocation::end_sessions_tx(conn, ctx, user_id, sids, reason)` and `end_all_sessions_tx(conn, ctx, user_id, keep, reason)`, called inside the transaction of the change after its locks and re-checks. `EndReason` is stored in `sessions.end_reason`.
- **Order inside the transaction:** `ended_at` + `end_reason` (the row is kept 30 days, DC4) → the sessions' `elevated_sessions` rows deleted and `admin:elevated:{sid}` cleared → each `sid` written to the denylist (`canis:revoked_sid:{sid}`, TTL `jwt_access_expiry` + 60 s; a Valkey error is logged and never stops the transition) → `pg_notify('kaiku_session_ended', {user_id, session_ids, all})` in chunks of ≤ 100 ids (the 8000-byte payload limit; `all` on the first) → the B.7 rule-2 cascade (`approvals::cascade::on_sessions_ended`: grants, enrolments, and the sessions' push subscriptions except a key phone's row, for every reason) → the caller commits.
- **After commit:** `spawn_session_end_listener` (one per process, its own connection) republishes the notice as `session_revoked` / `all_sessions_revoked` on `user:{id}`; sockets answer with an `error` event `SESSION_REVOKED` and close 1008. Every socket re-checks its committed row at least every 60 s (the backstop when Valkey or the listener is down). The CLI's ends reach the server through the same `NOTIFY`.
- **Failure directions:** a rolled-back transaction leaves a denylist entry that only over-revokes until it expires (safe). A failed denylist write leaves the commit authoritative: every request reads the row.
- **Cleanup:** `cleanup_expired_sessions` deletes ended rows 30 days after `ended_at` and lapsed rows 30 days after their last expiry (their step-up grants go with them, and their push subscriptions except a key phone's); `cleanup_finished_approvals` deletes finished challenges and ended enrolments 30 days after they ended.
- **Stable session id:** refresh rotates the session row in place, so the `sid` stays the same for the whole login. Do not change refresh back to delete-and-insert.

### Step-up and the two guards (F7, C27; replaces C24)

- **Guards** (`guards.rs`): `require_full` / the `require_full_session` layer → 403 `FULL_SESSION_REQUIRED` unless the committed session row is `full`. The step-up guard is `step_up::consume_tx(conn, auth, action, target)` → 403 `STEP_UP_REQUIRED`, called **inside the action's transaction**.
- **Grants** (`step_up_grants`): one action of the C27 registry (`StepUpAction`) and one canonical target (`StepUpTarget`: lowercase UUID, `others`, `""`; `target_hash = SHA-256(lp(target))`), ≤ 300 s (DB CHECK), single use, bound to the `sid` of a full session. `grant_tx`, `peek_tx` and `consume_tx` lock the caller's account (B.7 rule 1), then the session row, and re-check it live and full (B.7 rule 4); `consume_tx` also refuses a grant whose authenticator is no longer active. Ending a session or revoking an authenticator voids its open grants (`approvals::cascade`).
- **Methods:** a passkey assertion (LP: `grant_tx(.., StepUpVia::Passkey, AuthenticatorRef::passkey(id))`) or a `device_stepup` signature (C26). Never a password, TOTP, recovery code or OIDC. `GET /auth/reauth/methods` → `{passkey, device}`.
- **Admin area:** every `/api/admin/*` route except `/status` needs a full session (`require_system_admin` checks it after the admin check; C27). Pre-upgrade elevations are deleted by the assurance migration.
- **Admin elevation:** `POST /api/admin/elevate {reason|null}` = `require_full` + `consume_tx(admin.elevate, "")` + the elevation row and audit entry (`details.method` = `step_up:device` / `step_up:passkey`) in one transaction; 15 minutes, bound to the `sid`. Old bodies with `password`/`mfa_code` are ignored (still 403 without a grant). The password/TOTP and OIDC re-auth paths, `POST /auth/reauth/oidc/authorize/{provider_id}` and its callback branch are removed.
- **Own-account routes (L1b, C27):** full + a consumed grant, in one transaction under `lock_accounts([caller])`: `POST /auth/me/password {new_password}` (`password.set`, blocklist → 400 `PASSWORD_REJECTED {reason}`), `DELETE /auth/me/password` (`password.remove`; 409 `LAST_STRONG_AUTHENTICATOR` without an active strong authenticator), `/auth/mfa/setup` (peeks `totp.set`) + `/auth/mfa/verify` (consumes it), `/auth/mfa/disable` (`totp.remove`; a code in the body is ignored), `POST /auth/recovery-codes` (`recovery_codes.create`), `/auth/me/identities/authorize/{provider}` (`identity.link`, consumed when the flow starts), `DELETE /auth/me/identities/{id}` (`identity.unlink`/id), `DELETE /auth/sessions/{id}` (`sessions.end`/id), `DELETE /auth/sessions` (`sessions.end`/`others`), `POST /api/me/delete-account` (`account.delete`). Each records `step_up_action {action, target_label}` (`step_up::record_action_tx`) besides its own event. Password and TOTP changes start a new factor generation (`factors::replace_tx`). `current_password`, `revoke_others` and TOTP codes in these bodies are ignored; `verify_reauth`, the `reauth:{user_id}` lock and `with_reauth_limits` on these routes are gone.
- **Full without a grant:** `/api/admin/*` (except `/status`), bot token creation and reset (`/api/applications/{id}/bot`, `/reset-token`), incoming-webhook creation, listing and deleting push subscriptions by id (`GET /api/me/push-subscriptions`, `DELETE …/{id}`), guild deletion (`DELETE /api/guilds/{id}`), cancelling an issued enrolment (`DELETE /auth/enrollments/{id}`), `POST /api/keys/upload` (`require_full_session` layer on the handler). `POST /api/keys/backup` checks in the handler: a probation session may create the first backup, version 1 only (`ON CONFLICT DO NOTHING`, one statement, `created_by_chat_only`); replacing one needs a full session, which may replace a chat-only-made backup with any version. Registering and deleting push subscriptions by install id stay open under the ownership rules in `push/AGENTS.md`. The WebSocket `admin_subscribe` re-reads the socket's session row: live, full, a system admin, then the elevation (the cache is never enough on its own).
- **Elevation binding:** `require_elevated`, `/api/admin/status` and the WebSocket admin subscription look up `(user_id, session_id)`; the cache key is `admin:elevated:{session_id}`, dropped when the session ends. `DELETE /api/admin/elevate` de-elevates only the caller's session.

### Passkeys (LP, C29)

- **Module:** `passkeys/` — `config` (RP ID = `PUBLIC_URL` host, web origin, Android `apk-key-hash` origins from `PASSKEY_ANDROID_*`), `rp` (`webauthn-rs =0.5.5` in Kaiku's profile), `ceremony` (single-use Valkey state `passkey:ceremony:{id}`, 300 s, `SET NX` / `GETDEL`, fail closed), `queries` (`passkeys` table: `pending` | `active` | `revoked`, `ready_at` while pending, `enrollment_id`; `users.webauthn_user_handle`), `rp_pin` (DC5), `step_up`, `register`, `login`, `manage`, `desktop` + `desktop_page`, `assetlinks`.
- **Profile:** registration `residentKey: required`, UV required, attestation `none`, `excludeCredentials` = live credentials, `credProps` (`rk: false` → `PASSKEY_NOT_DISCOVERABLE`); sign-in discoverable (`allowCredentials: []`); step-up over the caller's active passkeys (DC3). The raw `clientDataJSON.origin` must equal an allowed origin **as a string** (Android origins first, then the web origin; never `tauri`) before the crate verifies. UV must be set and BE must equal the stored value on both paths; the signature counter is a signal only (B.1): the crate verifies against a working copy with counter 0, Kaiku audits a regression (`auth.passkey.counter_regression`) and still accepts the assertion, and `record_use` keeps the stored high-water mark (`GREATEST`).
- **Routes:** `POST /auth/passkeys/login/{start,finish}` (public → new full session via `issue_session_tx`, `auth_methods ["passkey"]`, C28 `sign_in` event; web: cookie, native: body; optional `username` hint must match; the assertion's **verified origin** decides between web and Android, for the token's place and the client class, never `X-Kaiku-Client`), `POST /auth/passkeys/step-up/{start,finish}` (full session → `StepUpGrant` via `grant_tx`), `POST /auth/passkeys/register/{start,finish}` (full + `passkey.add` grant: peeked at start, consumed at finish under `lock_accounts`), `GET`/`PATCH /auth/passkeys[/{id}]` (any session), `DELETE /auth/passkeys/{id}` (full + `passkey.remove` for that id; `ensure_not_last_strong`; revocation runs `cascade::on_authenticator_revoked`), `GET /.well-known/assetlinks.json`.
- **Guards and grants:** only L1a's (`guards::require_full`, `step_up::{grant_tx, peek_tx, consume_tx}`). `grant_tx` checks the producing authenticator is active **and the caller's own** (`strong::belongs_to`). A passkey grant dies with its session and its passkey. `grant_tx`, `peek_tx` and `consume_tx` lock the account before the session row, so LP's callers take the account lock before anything that references the account (the passkey grant before its audit row; register finish and remove before `consume_tx`). No route changes a session's assurance (CC4); a sign-in is never a step-up.
- **Desktop flow (F1 rev 4):** `POST /auth/passkeys/desktop/flows` (`X-Kaiku-Client: desktop` else `CLIENT_OUTDATED`; `sign_in` public, `step_up` bearer-bound and validated like `step-up/start`, `passkey.add` refused, DC12) → `GET /auth/passkeys/desktop/{flow_id}` (ceremony page, en/de) → `…/options` (fresh ceremony per load) → `…/finish` (form field `credential`) or `…/cancel` → **hand-off page** (`desktop_page::handoff_page`: one form POST to `http://127.0.0.1:P/callback/<path>` with `flow_id` + `code`|`error`, hashed script, `form-action` CSP, `no-store`, `no-referrer`, never a redirect) → `POST /auth/passkeys/desktop/redeem {flow_id, code, verifier}` (GETDEL; code ≤ 60 s, `keyed_hash(PasskeyHandoffCode)` + `ct_eq`, S256 verifier, step-up: the starting `sid`; re-checks account, passkey, session; any failure `PASSKEY_HANDOFF_INVALID`). The code is never logged, rendered, or put in a URL or API body. Flows live ≤ 10 min (`passkey:flow:{id}`).
- **Limits (B.5):** `AuthPasskey` (`RATE_LIMIT_AUTH_PASSKEY`, 60/60 s; the desktop ceremony page and its assets are outside it) per IP on public routes and per user behind a session; never `check_ip_not_blocked`, never `record_failed_auth`.
- **Error codes:** `PASSKEYS_UNAVAILABLE` 503, `PASSKEY_CEREMONY_INVALID` / `PASSKEY_INVALID` / `PASSKEY_UNKNOWN` / `PASSKEY_USER_MISMATCH` / `PASSKEY_NOT_DISCOVERABLE` / `PASSKEY_HANDOFF_INVALID` / `CLIENT_OUTDATED` 400, `PASSKEY_PENDING {ready_at}` / `PASSKEY_ALREADY_REGISTERED` / `PASSKEY_LIMIT` / `LAST_STRONG_AUTHENTICATOR` 409, `PASSKEY_CANCELLED` (hand-off `error` only).
- **Re-auth methods (C24/C27):** `GET /auth/reauth/methods` → `passkey` = an active passkey, `device` = an active key device.

### Error Handling

**AuthError** variants map to HTTP status codes in handlers:
- `InvalidCredentials`, `InvalidToken`, `TokenExpired` → 401
- `Forbidden` → 403 (valid token, insufficient permissions)
- `MfaRequired` → 403 `MFA_REQUIRED`
- `Database`, `Internal` → 500 Internal Server Error

**Never leak internal errors to client**. Log details server-side, return generic message.

### Testing

**Required Tests**:
- [ ] Token expiry (generate with custom `exp`, verify fails)
- [ ] Invalid signature (tamper with token)
- [ ] Password hash verification (correct vs incorrect)
- [ ] MFA code validation (current, past, future codes)
- [ ] OIDC state mismatch
- [ ] Rate limit enforcement (hit limit, get 429)

**Test Users**: Use separate database or transactions (`#[sqlx::test]`) to avoid polluting production data.

### Migration Checklist (if changing auth)

- [ ] Test with existing sessions (backwards compatibility)
- [ ] Plan token invalidation strategy (force re-login?)
- [ ] Update client-side token refresh logic
- [ ] Document breaking changes in CHANGELOG
- [ ] Review with Faramir (security implications)
