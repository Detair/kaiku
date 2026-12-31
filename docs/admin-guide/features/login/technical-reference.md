# The v1.0 login: technical reference

This is the security model of the Kaiku v1.0 login as the code on `main` (v1.0.0-rc.3)
implements it. It is written for operators who want to understand the guarantees, for reviewers,
and for client authors. Where the design documents and the code differ, this page describes the
code and says so in a **Code note**.

Sources: the design spec `2026-11-02-phone-key-login-and-simple-app-design.md` (revision 5), the
contracts C26–C29 with their amendments in `2026-10-22-v1-family-contracts.md` (both on the design
branch), the implementation notes in `docs/superpowers/plans/notes/2026-11-03-*`, and the code in
`server/src/auth/`, `server/src/approvals/`, `server/src/security_events/`, `server/src/cli/` and
`server/src/admin/`. The module overviews are `server/src/auth/AGENTS.md` and
`server/src/approvals/AGENTS.md`.

## Contents

1. [Threat model and goals](#1-threat-model-and-goals)
2. [Authenticators](#2-authenticators)
3. [Assurance classes and the two guards](#3-assurance-classes-and-the-two-guards)
4. [Sessions: refresh rotation and caps](#4-sessions-refresh-rotation-and-caps)
5. [Device signatures: `kaiku-sig-v1` (C26)](#5-device-signatures-kaiku-sig-v1-c26)
6. [Key devices and attestation](#6-key-devices-and-attestation)
7. [Sign-in flows](#7-sign-in-flows)
8. [Enrolment (SM2)](#8-enrolment-sm2)
9. [Step-up grants](#9-step-up-grants)
10. [Account requests (SM3)](#10-account-requests-sm3)
11. [Security events and notices (C28)](#11-security-events-and-notices-c28)
12. [Concurrency: the B.7 rules and lock order](#12-concurrency-the-b7-rules-and-lock-order)
13. [Per-account counters](#13-per-account-counters)
14. [What is deliberately not a security signal](#14-what-is-deliberately-not-a-security-signal)
15. [Known residual risks and coordinator decisions](#15-known-residual-risks-and-coordinator-decisions)
16. [Timers and constants](#16-timers-and-constants)
17. [Error-code reference](#17-error-code-reference)

## 1. Threat model and goals

The target is NIST SP 800-63B-4 AAL2 for every account with a phishing-resistant option offered
(passkeys), and OWASP ASVS 5 Level 2 for authentication and session management. AAL3 is a
non-goal. The design defends against:

- an attacker who knows a password and spams confirmations (there are no approval prompts);
- QR phishing (QRLjacking): a relayed QR sign-in yields only a chat-only session;
- a stolen browser or desktop session becoming a permanent takeover (it cannot add or remove
  authenticators);
- a family locked out by IP blocks on its shared address (strong paths are never IP-blocked);
- recovery that is weaker than sign-in (every recovery waits and can be cancelled through
  independent routes);
- e-mail as a key (there is no e-mail login or reset of any kind).

Out of scope: software already running on the user's own computer (as for any loopback hand-off,
RFC 8252), a compromised server, iOS.

## 2. Authenticators

| Authenticator | Role | Session it creates |
|---|---|---|
| Passkey (WebAuthn L3, discoverable, UV required) | sign-in, step-up | full |
| Key device (Kaiku Android app, P-256 key in the Android Keystore, UV per use) | its own sign-in (device-key sign-in), step-up, approver for sign-ins on PCs and for enrolments | full on the device itself; PCs it confirms get probation |
| TOTP | second step after a password or OIDC; one factor of an account request | probation |
| Recovery codes | one factor of an account request only; never a sign-in factor | – |
| Password (optional) | first factor only; one factor of an account request | – |
| OIDC | first factor via the IdP, handled like a password; a fresh OIDC sign-in can be one request factor | probation |

**Strong authenticator** = an `active` passkey or an `active` key device. Lifecycle (SM4):

```mermaid
stateDiagram-v2
    [*] --> active: enrolment done (own, cli, registration, admin on a new account)
    [*] --> pending: enrolment done for a request or an admin setup of an existing account
    pending --> active: its account request completes
    pending --> [*]: request cancelled, expired or void (row dropped or revoked)
    active --> revoked: owner removes it (step-up) / sign out and remove this phone
    active --> revoked: admin "Remove device now" / kaiku-admin devices remove
    active --> revoked: "That wasn't me" on a sign-in it made or on its addition
    active --> revoked: a completed request named it lost
    active --> revoked: Android invalidated the key / account deleted / RP ID change (passkeys)
    revoked --> [*]
```

`pending` and `revoked` authenticators authenticate nothing. A user cannot remove their own last
strong authenticator (`LAST_STRONG_AUTHENTICATOR`); an admin can.

**Passwords** are optional, 8–128 characters, no composition rules, checked against a bundled
top-100k breached-password list (SecLists, MIT) and context words (`kaiku`, the user name, display
name and server name, whole and per word of at least 4 characters, case-insensitive substring) →
400 `PASSWORD_REJECTED {reason: length|breached|context}`. Hashed with Argon2id.

**Recovery codes:** 10 codes of 13 characters from the RFC 4648 base32 alphabet (65 bits each),
shown `ABCDE-FGHIJ-KLM`, one generation per set, stored as an HMAC-SHA256 under `AUTH_HMAC_KEY`
over the account id and the code. A check is one indexed lookup, the same for a known and an unknown
name; input that cannot be a code by its form is refused without it.

**Password checks at a time.** All password and bot-token hashing runs in a fixed number of places
(`AUTH_KDF_CONCURRENCY`, default 4, 19 MiB each); starting an account request uses at most half of
them. When all are taken, up to four callers per place wait at most 2 s; any other gets 503
`SERVICE_UNAVAILABLE` with `Retry-After: 2`, the same for every name. A route
that counts tries takes the place before it counts, so a busy answer changes no counter; a recovery with
a password takes it before it looks at the name or the code.

**Credential states and generations.** A password and a TOTP secret are `active`, `throttled` or
`compromised` (the entry and exit table is in the
[admin guide](admin-guide.md#factor-states)). The password, the TOTP secret and the recovery-code
set each have a **generation** that changes when the factor is replaced, removed or marked
compromised. Login attempts and account requests record the generations they used; a new
generation ends them (rule 2, section 12). A throttle starts no generation.

## 3. Assurance classes and the two guards

A session's assurance is set by `session_issue::issue_session_tx` at creation and never changes.

| `auth_methods` | Created by | Assurance |
|---|---|---|
| `["passkey"]` | passkey sign-in | full |
| `["device_key"]` | device-key sign-in of an active key device | full |
| `["qr"]` | QR sign-in confirmed by a key device | probation |
| `["password","phone_confirm"]`, `["oidc","phone_confirm"]` | first factor + phone confirmation | probation |
| `["password","totp"]`, `["oidc","totp"]` | first factor + TOTP | probation |
| `["legacy"]` | every session that existed before the upgrade | probation |

A full session must name exactly one authenticator (DB CHECK `full_needs_authenticator`).

**The authoritative session check** (`session_check.rs`). Every authenticated request, WebSocket
handshake and re-check, the `?token=` download path, refresh and device-key sign-in decide from
the committed `sessions` row, read by primary key:

- live = `ended_at IS NULL AND expires_at > NOW() AND absolute_expires_at > NOW()`, with the user's
  ban state in the same query;
- order: the Valkey denylist first (a hit rejects at once; a miss or an unreachable denylist falls
  through), then the row. A missing, empty or unreachable denylist never makes a session valid;
- no `sid` claim, no row, not live, another user's session, or the system account → 401
  `INVALID_TOKEN`; banned → 403 `ACCOUNT_BANNED`;
- there is **no positive cache** of live sessions; the access JWT's `assurance` claim is display
  data for clients only.

**The two guards:**

1. *Full session* (`guards::require_full`, `require_full_session` layer) → 403
   `FULL_SESSION_REQUIRED` unless the committed row is `full`.
2. *Step-up grant* (`step_up::consume_tx(conn, auth, action, target)`, called **inside** the
   action's transaction) → 403 `STEP_UP_REQUIRED` unless a matching unexpired grant exists for this
   `sid`, whose authenticator is still active.

| Class | Allowed |
|---|---|
| any session, probation included | chat, DMs, voice and calls, WebSocket; `GET /auth/me`, profile name and avatar; notification and preference settings; own-account reads (`/api/me/security`, `/api/me/security-events`, `/api/approval-devices`, `/auth/passkeys`, `/auth/sessions`, `/api/me/account-requests`); `POST /auth/logout`; owner-rule part 2 actions (section 10) |
| full | the recovery contact's confirmation; cancelling a set-up link (`DELETE /auth/enrollments/{id}`); finishing a provider link (`POST /auth/me/identities/link`, only the session that started it); `/api/admin/*` except `/api/admin/status` (with elevation where it applies); bot token creation and reset, incoming-webhook creation; `GET /api/me/push-subscriptions` and `DELETE /api/me/push-subscriptions/{id}`; `DELETE /api/guilds/{id}` (the owner still decides); `POST /api/keys/upload`; replacing an existing key backup with `POST /api/keys/backup` (a probation session may create the account's first backup, only as version 1 and in one statement, so two first uploads at once store exactly one; the backup remembers that, and a full session may replace it with any version, after which the version rule applies as before; reading keys and the backup, and claiming another user's prekey, stay open) |
| full + step-up | every action of the step-up table (section 9) |
| unchanged | every other route keeps its own permission checks and is open to probation |

**Who a push subscription belongs to.** A key phone's notification registration belongs to its key
device and to no sign-in; every other registration belongs to the sign-in that made it.

- *A key phone's row* is a row whose install id is the install of an active or pending key device of
  the account. It belongs to the device: no session end touches it, whatever the reason; it goes when
  the device is revoked (for cause in the revoking transaction, also when an account request
  withdraws or replaces its pending phone; otherwise in a second step after the removal notice's
  delivery) and with the account. What removes any row removes it too: a full session's delete or
  new registration, a full caller's pruning at the account cap, the same address registered in
  another account, the provider reporting the address dead. Within the account, only a full session
  may register, overwrite or delete it. A
  probation caller that names such an install id is refused (register: 403 `FULL_SESSION_REQUIRED`,
  nothing changed, also when no row exists yet; delete-by-install: skipped, 204), and neither its
  same-endpoint path nor its pruning touches such a row, whoever owns it. A revoked device's install
  is not protected.
- *Every other row* belongs to the session that registered it (`push_subscriptions.session_id`, no
  foreign key; a missing or ended session counts as not live) and is deleted in the transaction
  that ends that session, for every end reason (`approvals::cascade::on_sessions_ended`), except
  that the rows of a key phone's own install stay with a session ended because that phone was
  removed; the removal deletes them. A session ended from another device loses its rows too; the
  released app on that phone registers again at its next registration pass once its record is older
  than a day; a phone signed out from elsewhere whose app keeps running can be without
  notifications for longer than a day.
- "End all other sessions" (`DELETE /auth/sessions`) also deletes, in the same transaction, every
  registration of the account that is not a key phone's and not the acting session's, whoever owns
  it (an ended, lapsed or already removed session, or none).
- The routine that removes expired session rows (30 days after the end or the last expiry) deletes
  their registrations in the same transaction, never a key phone's.
- Registering stores the caller's `sid` as the owner, under the caller's session row lock (`FOR
  SHARE`), so a session that is being ended either waits for the registration and then deletes the
  row, or has ended and the registration answers 401 `INVALID_TOKEN`.
- A probation caller may overwrite (same install id, or same endpoint) or delete a row that is not
  a key phone's only if it is its own, has no owner, or its owner is no longer live; otherwise
  registering answers 403 `FULL_SESSION_REQUIRED` and changes nothing, and delete-by-install skips
  the row (still 204). Full sessions may overwrite and delete any row of the account, as before.
- A probation session's own pruning keeps the row it just registered and its most recently used
  other row; a key phone's row is neither counted nor pruned there. At the account cap of 10, a
  probation caller prunes only rows that are not a key phone's and that are its own or whose owner
  is missing or no longer live when the registration checks it; a full caller prunes the oldest
  rows, whatever they are. The owner's liveness is read without a lock, so a sign-in whose refresh
  crosses its own inactivity instant at that moment can lose its row.
- A device-key sign-in takes over the install's rows that have no owner or whose owner is a session,
  still on record, of a key device of that install (the released Android app does not register
  again by itself while its local record is younger than a day and its provider, address, account
  and server are unchanged).
- The upgrade gives rows of an active key device's install that device's newest live session; all
  other rows start without owner. Nothing is deleted.

What stays (residual):

- The registration of a sign-in that lapsed without an end, unless it is a key phone's, keeps
  receiving content-free wakes until something deletes it, for example "end all other sessions",
  the clean-up of its session row (from 30 days after its last expiry), a takeover or deletion by
  another session of the account, the account cap, or the provider reporting the address dead.
- A registration without an owner from before the upgrade that is not a key phone's keeps receiving
  wakes until something deletes it, for example its phone registering again, "end all other
  sessions", another session taking it over or deleting it, the same address registered in another
  account, or the provider reporting the address dead. Under a key phone's install it is that
  phone's registration (see below).
- Whoever holds a phone's exact endpoint (FCM token or UnifiedPush URL) can move it to another
  account by registering it there, as before.
- Any address registered under an install id before that install became a key phone counts as the
  key phone's registration once it is one: at a first setup, when a removed phone is set up again,
  and for rows that existed before the upgrade. Normally that is the phone's own address. If it is
  another, the phone gets no notifications through it and that address receives the account's
  content-free wakes, without a fixed time limit. The phone's next own registration from its full
  session replaces it, removing the phone as a key deletes it, and a full session can also replace
  or delete it; the provider reporting that address dead deletes it too. Session ends, "end all
  other sessions" and setting the same install up again do not remove it.

## 4. Sessions: refresh rotation and caps

| | Browser (`web`) | Desktop | Android |
|---|---|---|---|
| Access JWT | 15 min (`JWT_ACCESS_EXPIRY`) | 15 min | 15 min |
| Refresh inactivity (sliding) | 7 d (`JWT_REFRESH_EXPIRY`) | 7 d | 7 d |
| Absolute cap from creation | 30 d | 90 d | 90 d, then device-key sign-in |
| Refresh token transport | `__Secure-kaiku_refresh` cookie, HttpOnly, `SameSite=Strict`, `Path=/auth` | response body, kept in Rust (keyring) | response body, Keystore-wrapped storage |

The client class comes from `X-Kaiku-Client: desktop|android`; anything else is `web`.

**Refresh rotation with reuse detection** (`refresh.rs`, RFC 9700 §4.14.2). The refresh JWT carries
`{sub, exp, iat, typ, jti, sid, gen}`, signed by the server's key; the row stores the generation,
`jti`, issue time and retry time. Under the session's row lock:

- `gen` = the row's and the token matches → rotate in place (`gen + 1`, new `jti`, sliding expiry
  capped at the absolute cap). The `sid` stays stable for the whole sign-in;
- `gen` = the row's − 1, presented within **120 s** of that rotation → the **identical**
  successor again (a lost response; re-signed from the stored `jti`/`iat`), as often as it is
  asked for. The apps retry a refresh without an answer well inside this window. At most **5**
  consecutive generations may need this (`refresh_retry_streak`); one more is reuse, because two
  holders in step present the spent token every single time, and lost responses do not;
- any other earlier `gen` → reuse: the session ends (`refresh_reuse`) with a `session_ended_reuse`
  notice → 401 `SESSION_REUSED`;
- anything unrecognised (a higher `gen`, a forged token) → 401 `INVALID_TOKEN`, nothing changes;
- legacy tokens (no `gen`) matching the stored hash rotate once into the new format, so a copy made
  before the upgrade is only recognised as reused from the second rotation on;
- inactivity or the absolute cap → 401 `SESSION_EXPIRED` (the cap also ends the row);
- check order: signature → row exists for `sub` → ban (403 `ACCOUNT_BANNED`) → ended or denylisted
  (401 `INVALID_TOKEN`) → absolute cap / inactivity → generation logic.

Clients serialise refreshes: a Web Lock (`kaiku-refresh`) across browser tabs, one Rust task on the
desktop, a single flight on Android. In a browser the same lock is held while a sign-in finishes
(from the request that sets the session cookie until the client has taken the new token) and while a
sign-out is caught up on through the cookie, so none of them works with a cookie that is just being
replaced.

**Ending sessions** (`revocation::end_sessions_tx`, `end_all_sessions_tx`), inside the transaction
of the change, after its locks and re-checks: set `ended_at` and `end_reason` (rows are kept 30
days) → delete the sessions' elevations and the `admin:elevated:{sid}` cache → write each `sid` to
the denylist (`canis:revoked_sid:{sid}`, TTL = access lifetime + 60 s; a Valkey error is logged and
never stops the transition) → `pg_notify('kaiku_session_ended', …)` in chunks of at most 100 ids →
commit. After commit a listener republishes the end on `user:{id}`; sockets get `error
SESSION_REVOKED` and close 1008. Every socket also re-reads its row at least every 60 s.
End reasons: `logout`, `revoked`, `others_revoked`, `password_changed`, `ban`, `account_deleted`,
`refresh_reuse`, `limit`, `authenticator_revoked`, `superseded`, `repudiated`, `request_completed`,
`upgrade`, `cli`, `absolute_cap`, `factor_ended`.

**What a session remembers about its sign-in** (`session_issue::issue_session_tx`, never changed
afterwards): besides `auth_methods` and the authenticator of a full session,

- `approved_by_type`/`approved_by_id`: the key device that confirmed a probation sign-in (QR,
  password + phone, OIDC + phone; the attempt's `claimed_by_device`, re-checked active under the
  account lock at collect). A TOTP sign-in has none, also when a phone had claimed the attempt.
  Revoking that key device, for any reason, ends the session (`authenticator_revoked`). Sessions
  from before the upgrade whose confirming device is no longer known have `approved_by_type` set
  and `approved_by_id` `NULL`: they end when a key device of the account that had been active
  (`activated_at` set) is revoked; one that was only ever pending confirmed nothing.
- `password_generation`/`totp_generation`: the generations the sign-in used (the same values as the
  `sign_in` event's `details.factors`). When such a generation ends (replaced, removed or marked
  compromised), the session ends (`factor_ended`). Owner-rule part 2 (repudiation and request
  cancel) keeps its acting session only when it proved a **recovery code**. A TOTP proof gives no
  exception: the acting session ends like every other session that used an ended generation, and
  stays only if it used none (a TOTP is known to whoever signed in with it, so it cannot tell the
  owner's session from another). A pre-v1 `{legacy}` session carries the account's generations at
  the upgrade.

**At the upgrade** the migration fills these columns for live sessions and ends the ones whose
origin had already ended: an exact approver that is no longer `active` (`authenticator_revoked`); an
unknown approver when a key device of the account that had been active (`activated_at` set) was
revoked no earlier than one minute before the session's `created_at` — the rule for unknown
approvers applied to the past (`authenticator_revoked`); or a recorded generation older than the
account's current one (`factor_ended`). It writes only the rows (no denylist, no `NOTIFY`); the
server has restarted, and every request and refresh reads the row, so such a session is refused from
its first request. A generation in an old `sign_in` event that is not a whole number is skipped (the
account's current generation is used instead).

**Not reached by these rules:** a `{legacy}` session (no approver) of an account with neither a
password nor TOTP ends only with its 30-day cap, logout, a session end or a completed request; the
sessions of a phone or passkey added through a removed phone stay until that one is removed or the
sessions are ended (the removal's notice names that phone or passkey, section 11).

An ended session answers like any other: `error SESSION_REVOKED` and close 1008 on its socket, 401
`INVALID_TOKEN` on refresh and on every bearer request.

**Concurrent sessions:** at most `MAX_SESSIONS_PER_USER` (50) live sessions; a new sign-in beyond
that ends the least recently used one (`limit`, notice `session_ended_limit`).

## 5. Device signatures: `kaiku-sig-v1` (C26)

Every key-device signature answers a single-use server **challenge** of the approvals core
(`server/src/approvals/`). Approvals carry a transferred secret; proofs carry none.

| Kind | Byte | Variants | Answered at | `response` | TTL |
|---|---|---|---|---|---|
| `login` | 0x01 | `qr` 1, `password` 2, `oidc` 3 | `POST /api/approvals/{id}/answer` | the 32 scanned QR token bytes | 120 s from the claim (at most the attempt's deadline) |
| `enroll` | 0x02 | `own` 1, `admin` 2 | `POST /api/approvals/{id}/answer` | the 6 typed digits as ASCII | until the enrolment code expires (≤ 5 min) |
| `device_login` | 0x03 | – | `POST /auth/device-login` | empty | 120 s |
| `device_stepup` | 0x04 | – | `POST /api/approvals/{id}/answer` | empty | 120 s; the grant ≤ 300 s |
| `enroll_pop` | 0x05 | – | `POST /auth/enrollments/claim` | empty | the setup token's lifetime |

`login` is answered approve or report; `enroll` approve only (its "No" is the unsigned deny, which
cancels the enrolment); proofs approve only. Bytes 0x10–0x1F are reserved for v1.1 agent kinds; a
v1.0 device refuses every kind byte it does not know. Every challenge is single use and expires
within 10 minutes (DB CHECK); its `expires_at` is whole seconds.

**Signed message** (`signing.rs`):

```
M            = "kaiku-sig-v1" ‖ kind[1] ‖ challenge_id[16] ‖ nonce[32] ‖ i64be(expires_at)
               ‖ lp(origin) ‖ user_id[16] ‖ device_id[16] ‖ context_hash[32]
               ‖ decision[1] ‖ lp(response)
context_hash = SHA-256("kaiku-sig-context-v1" ‖ kind ‖ C)
lp(x)        = u32be(len(x)) ‖ x
```

- `nonce`: 32 CSPRNG bytes per challenge; with single use and the expiry every signature is
  unreplayable, proofs included.
- `origin`: the ASCII origin of `PUBLIC_URL` (`https://chat.example.com`: lower case, no trailing
  slash). Changing the domain invalidates every device signature.
- `user_id`: the approver (for `enroll_pop` the subject); `device_id`: the answering device's
  per-install id (the same value as its push `device_id`).
- `decision`: approve 0x01, deny 0x02 (reserved, never signed in v1.0), report 0x03.
- UUIDs are 16 bytes in RFC 9562 order; strings are the UTF-8 bytes exactly as received in JSON.

**Canonical contexts C** (field order binding):

| Kind | C |
|---|---|
| `login` | `attempt_id ‖ collection_hash ‖ variant ‖ client_class ‖ lp(client_label) ‖ i64(created_at) ‖ lp(server_name) ‖ lp(place) ‖ lp(username)` |
| `enroll` | `enrollment_id ‖ subject_id ‖ lp(subject_username) ‖ variant ‖ authenticator_type ‖ new_key_hash ‖ lp(label) ‖ claimant_check` |
| `device_login` | `client_class` |
| `device_stepup` | `sid ‖ lp(action) ‖ target_hash ‖ lp(target_label)` |
| `enroll_pop` | `enrollment_id ‖ new_key_hash ‖ attestation_challenge ‖ lp(subject_username)` |

`client_class`: web 1, desktop 2, android 3. `authenticator_type`: key_device 1, passkey 2.
`claimant_check`: none 0 (`own`), in_person 1, called_back 2. `collection_hash` is the attempt's S256
challenge (native) or SHA-256 of its cookie secret (web). `new_key_hash` is SHA-256 of the new key's
SPKI DER, or of the raw passkey credential id. `place` is `""` in v1.0.

**What the device checks before it asks for UV:** the magic; `kind` equals the screen it shows;
the challenge id; `origin` equals its pinned server; `user_id` is its user (for `enroll_pop` the
subject returned with the challenge); `device_id` is itself; `expires_at` lies in the future (60 s
skew); and `context_hash` recomputed from the JSON `context` equals the prefix's. It displays only
values from that parsed context, so the signature covers exactly what the phone showed. The server
sends `signing_prefix` = M up to and including `context_hash`; the device appends `decision ‖
lp(response)`.

**Keys and signatures:** P-256; `public_key` = base64url SPKI DER (Android `getEncoded()`);
`signature` = base64url ASN.1 DER ECDSA-SHA256 over the whole M (the app never prehashes);
verifiers accept high and low `s`.

**Order of the response check:** for `login` the server compares the `response` with the stored
keyed hash first (mismatch → 400 `APPROVAL_RESPONSE_MISMATCH`, nothing changes); for `enroll` it
verifies the signature first, so only the issuing device can spend a try, then compares (wrong →
400 `ENROLL_CODE_WRONG {tries_left}` and the challenge is spent; the third → 410
`ENROLLMENT_FAILED`).

**Golden vectors** are in `mobile/android/app/src/test/resources/golden/kaiku_sig_v1.json`, read by
the server and the Android tests (never regenerated). The test key is public and only for tests.

**Secrets.** Every pre-session secret (QR tokens, collection secrets, setup tokens, typed codes,
claim secrets, request secrets, registration tickets, hand-off codes) is 256 bits from a CSPRNG
(codes: 6 digits by rejection sampling), single use, stored only as an HMAC-SHA256 under
`AUTH_HMAC_KEY` with a domain per purpose, compared in constant time. Never a UUID, never a plain
hash of a code.

## 6. Key devices and attestation

- **One key per device in v1.0:** `K_approve` (P-256), non-exportable, hardware-backed (TEE, or
  StrongBox where available), UV on every use.
- **UV classes** (`uv_class`): `per_use` (API 30+: biometric strong or device credential per
  signature) and `window_10s` (API 26–29 phones with only a PIN, pattern or password: a key with an
  authentication window of at most 10 s, opened by a credential prompt immediately before each
  signature; a documented deviation).
- The app checks for a secure lock screen and a hardware key store **before** anything is scanned
  or typed. Adding a fingerprint later does not invalidate the key; removing the screen lock does,
  and the app then reports `POST /api/approval-devices/{id}/invalidated` (event `key_invalidated`).
  Only that counts as invalidated: no secure lock screen, or Android's own "permanently invalidated"
  answer. A key that Android does not find, or any other Keystore error, fails the signature with its
  own text; nothing is reported and nothing is deleted. The same holds when Android gives no answer
  about the lock screen. On a signed-in key phone the text for a missing key offers **Set this phone
  up again**: after a dialog the app checks once more that the key is missing, sends the same
  `invalidated` report (it needs the key's session, no signature), and only when the server confirmed
  it deletes the record, signs out and opens the scanner for setup codes. If the phone cannot delete
  the record then, it signs out all the same and says so on "Confirm it's you"; the same button then
  only deletes the record, without asking the server. A signed-out phone has no
  session for the report, so it is removed on another device or by an admin.
- **Attestation minimum** (`approvals/devices/attestation.rs`). The claim carries the attestation
  chain (leaf first, at most 8 certificates of at most 8 KiB each). The chain is stored
  **unverified** (verification against Google's roots and revocation list is deferred to v1.x).
  The server reads the leaf's key-description extension (OID 1.3.6.1.4.1.11129.2.1.17) and refuses
  (400 `DEVICE_UNSUITABLE`):
  - `attestation_missing`: no chain, no extension, or an unreadable one (also an unreadable
    `authTimeout`);
  - `attestation_properties`: security level below TEE (the lower of attestation and KeyMint
    level), no hardware-enforced user authentication (`userAuthType` none or `noAuthRequired`), a
    timeout other than per-use (absent or 0) or 1–10 s for `window_10s`, an attestation challenge
    other than the enrolment nonce, or a leaf that certifies another key than the claimed one.

  This catches app bugs, not a modified app; the residual is listed in section 15.
- **Origin pinning:** a configured app accepts only QR payloads and links of its own server. Only
  an unconfigured app opened with a setup link accepts a server, and it shows the server name first.
- **Screen hardening:** `FLAG_SECURE`, touch filtering when obscured; lock-screen notifications are
  private and never carry an approving action.
- **Re-enrolment on the same install** as an `active` key replaces it (full revocation cascade,
  `authenticator_removed` recorded). A key that would be `pending` (admin setup of an existing
  account, request) never replaces a live key, and no enrolment replaces its own issuer's device:
  400 `ENROLLMENT_DEVICE_IN_USE`.

## 7. Sign-in flows

### 7.1 Login attempts (SM1)

QR sign-in, password and OIDC sign-ins share one state machine. The PC authenticates every call
after the create with its **collection secret**: native clients send `client_challenge` =
S256(verifier) at the create and the `verifier` on every later call; browsers get the HttpOnly
cookie `__Secure-kaiku_attempt` (`Path=/auth/login-attempts`). Native clients must send the
challenge and browsers must not (`CLIENT_OUTDATED` / `VALIDATION_ERROR` otherwise).

```mermaid
stateDiagram-v2
    [*] --> open: create (QR) / correct first factor (password, OIDC)
    open --> claimed: an eligible key device claims the current token
    claimed --> open: release, or the claim challenge expires
    claimed --> approved: UV signature with the token as response
    claimed --> denied: No (unsigned)
    claimed --> reported: I didn't start this (signed)
    open --> consumed: TOTP step (password/OIDC only)
    claimed --> consumed: TOTP step (password/OIDC only)
    approved --> consumed: collect within 60 s
    open --> cancelled: the PC closes it
    claimed --> cancelled: the PC closes it
    open --> expired: 10 min, or the first factor's generation ends
    claimed --> expired
    approved --> expired: not collected, approving device revoked, or generation changed
    consumed --> [*]
    denied --> [*]
    reported --> [*]
    cancelled --> [*]
    expired --> [*]
```

- The attempt lives at most 600 s. The QR token is minted, never stored in plain, and replaced on
  a poll once it is 60 s old or was used by a claim; a rotation resets no counter. The response
  carries `qr` only when it minted a token.
- Poll: `POST /auth/login-attempts/{id}/poll {verifier?, wait: 0..25}` long-polls; at most 32
  concurrent long-polls per process, beyond that answered at once.
- A claim needs an active key device, from its own live full session, with `may_approve` on; for
  `password`/`oidc` attempts it must be the attempt's own user (`LOGIN_ATTEMPT_OTHER_ACCOUNT`).
- Collect within 60 s after `approved`, while the approving device is still active and (password
  attempts) the password generation unchanged; tokens are minted at consumption.
- An F3/F4 attempt that ends without a session after a correct first factor records one
  `sign_in_not_finished` event (coalesced).

QR payload (read only by the in-app scanner; the app registers no intent filter for it):
`kaiku://login/v1?o=<percent-encoded origin>&t=<b64u token>`.

### 7.2 QR sign-in (F2) → probation

```mermaid
sequenceDiagram
    participant PC as PC (browser or desktop)
    participant S as Server
    participant P as Key phone
    PC->>S: POST /auth/login-attempts {client_challenge?}
    S-->>PC: 201 attempt + qr (token, 60 s) [web: attempt cookie]
    loop until a state change or a new token
        PC->>S: POST /auth/login-attempts/{id}/poll {verifier?, wait}
    end
    P->>P: scan, check origin = pinned server
    P->>S: POST /api/approvals/claim {token} (own full session)
    S-->>P: 201 ApprovalChallenge (login/qr) + context
    P->>P: recompute context_hash, show context, "Yes, sign in"
    P->>P: UV (screen lock), sign M with response = token
    P->>S: POST /api/approvals/{id}/answer {decision: approve, response, signature}
    S->>S: compare response first, then verify signature
    S-->>P: 200 {state: approved}
    PC->>S: poll → approved
    PC->>S: POST /auth/login-attempts/{id}/collect {verifier?}
    S-->>PC: 200 AuthResponse (probation, auth_methods qr)
    S-)P: sign_in notice with "That wasn't me"
```

A bystander who photographs the QR gets nothing without the PC's collection secret. A phishing page
that shows the victim the attacker's own QR is *not* stopped by this; the result is still only a
probation session (section 15).

### 7.3 Password (or OIDC) plus phone confirmation (F3) and TOTP fallback (F4) → probation

```mermaid
sequenceDiagram
    participant PC
    participant S as Server
    participant P as Key phone
    PC->>S: POST /auth/login {username, password, client_challenge?}
    alt wrong password, unknown user, no or disabled password, no second step
        S-->>PC: 401 INVALID_CREDENTIALS (same text, status and work)
    else active key device with may_approve
        S-->>PC: 202 {status: confirmation_required, attempt (password, qr, totp_available)}
        P->>S: claim + answer as in 7.2 (the phone says "after someone entered your password")
        PC->>S: collect → 200 AuthResponse (probation, password+phone_confirm)
    else active TOTP, no eligible key device
        S-->>PC: 202 {status: totp_required, attempt (qr: null)}
        PC->>S: POST /auth/login-attempts/{id}/totp {verifier?, code}
        S-->>PC: 200 AuthResponse (probation, password+totp)
    end
```

- "Phone not at hand?" is the same TOTP route on a `confirmation_required` attempt, in `open` or
  `claimed` (a claimed challenge becomes void). A TOTP step on a QR attempt → 403 `TOTP_UNAVAILABLE`.
- The TOTP step needs the first factor unchanged and not disabled (else 410 `LOGIN_ATTEMPT_ENDED
  {state: expired}`) and TOTP `active` (else 403 `TOTP_UNAVAILABLE`); a wrong or replayed code → 401
  `INVALID_MFA` and counts (section 13). Each 30 s TOTP step is accepted once per account.
- "I didn't start this" on a password attempt marks the password generation `compromised`.
- With `auth_methods_allowed.local = false`, `/auth/login` and a bootstrap start with a password
  answer 403 `AUTH_METHOD_DISABLED` before any counter, place or lookup, the same for every name.
- `mfa_code` on `/auth/login` → 400 `CLIENT_OUTDATED`. A banned account with a correct password and
  a second step gets 403 `ACCOUNT_BANNED` (coordinator decision, section 15).

### 7.4 OIDC on the web, the desktop and Android (F3 variant)

The OIDC callback never creates a session. It creates an `oidc` login attempt and continues as
7.3 (confirmation QR or TOTP). A passwordless account signed in by OIDC alone gets the neutral
answer. An identity linked to no account is handed back as `OIDC_ACCOUNT_NOT_FOUND` through the
flow's own channel (`postMessage` `error`, the hand-off page's `error`, `kaiku://…?error=`); nothing
is stored, and no sign-in creates an account. The start's `client_challenge` becomes the attempt's collection challenge.

```mermaid
sequenceDiagram
    participant C as Client
    participant B as Browser / Custom Tab
    participant S as Server
    participant I as IdP
    alt Web
        C->>B: popup GET /auth/oidc/authorize/{provider}
        B->>I: authorize
        I-->>B: redirect to PUBLIC_URL/auth/oidc/callback
        B->>S: callback
        S-->>B: page: postMessage {type: oidc-callback, status, attempt} + attempt cookie
    else Desktop
        C->>C: bind 127.0.0.1:0, draw callback_path + verifier
        C->>S: authorize, X-Kaiku-Client: desktop {loopback_port, callback_path, client_challenge}
        S-->>C: {url, flow_id}
        C->>B: open url in the system or chosen browser
        B->>I: authorize
        I-->>B: callback
        B->>S: callback
        S-->>B: hand-off page (form POST of flow_id + code to 127.0.0.1)
        B->>C: POST /callback/{callback_path}
        C->>S: POST /auth/oidc/desktop/exchange {code, verifier}
    else Android
        C->>S: authorize, X-Kaiku-Client: android {client_challenge}
        S-->>C: {url} (https only)
        C->>B: Custom Tab
        B->>I: authorize
        I-->>B: callback
        B->>S: callback
        S-->>B: redirect to kaiku =//auth/callback?code=…
        B->>C: app link
        C->>S: POST /auth/oidc/desktop/exchange {code, verifier}
    end
    S-->>C: 202 LoginStep (oidc attempt) or neutral 401
```

**Linking a provider** (Settings, full session + `identity.link` grant): the same round trip, but the
callback links nothing. After its checks (starting session live, account not banned, an admin
elevated, identity not linked elsewhere) it stores the proven identity for 60 s under the SHA-256 of
a random code (`oidc:link:…`) and hands back only that code: `postMessage {type: oidc-link-callback,
success, provider_slug, link_code}` to the popup's own origin, or `?link_code=…` on the desktop's
loopback address. `POST /auth/me/identities/link {code}` then links it: any try uses the code up, the
caller must be the session that started the flow (else 400 `OIDC_LINK_INVALID`), and under the
account lock the session is re-read live and full, the ban, the switch for provider sign-in, the
provider (enabled, issuer unchanged), the elevation of an admin and conflicts (409
`IDENTITY_ALREADY_LINKED`) are decided. An identity already linked to the account is a success.

**An identity belongs to its issuer:** `user_identities` is unique by `(provider_slug, subject,
issuer)`; `issuer` is the provider's `issuer_url`, with manual addresses the three that decide whose
identity comes back, joined by one space (`authorization_url token_url userinfo_url`). Sign-in, link
and request factor match only rows of the provider's current issuer. Rows of another issuer stay
listed in Settings (`active: false` in `GET /auth/me/identities`) and can be unlinked. The migration
fills in the issuer of each configured provider; a row whose provider was gone has none, never signs
in, and does not keep the same subject from being linked to another account. For a provider found by
discovery the subject is that of the verified ID token (required), and the user info must name the
same one.

**A provider with an issuer address is used only through its discovery,** also for the user info. If the
discovery fails when the providers are loaded (at the start and after each change in the admin area),
the provider is not available; its manual addresses are never used instead. The server tries it again,
at most once per 30 s, when a flow asks for it (the start waits for the answer) or when the providers
are listed (`GET /auth/oidc/providers`, `GET /api/settings`; in the background). If the providers
cannot be read from the database after a change, the changed one is not available until the next flow
that asks for it loads it. Requests to a provider follow no redirect, wait at most 10 s and accept only
a 2xx answer.

**Decisions hold what they read:** starting a sign-in, linking, and starting an account request with a
provider lock the account, for a link the session, then share-lock the switch for provider sign-in and
the provider row, in this order. A change by an admin takes effect before or after the decision, never
in between.

**Unlinking** ends, in the same transaction, the account's live sessions whose `auth_methods` contain
`oidc` (`factor_ended`; a session does not record which provider it used), expires its open `oidc`
attempts and voids its open account requests with an `oidc` factor. A sign-in or request factor that
was proven before and not yet used finds the identity gone, also when another identity of the same
provider was linked since.

The one-time sign-in code lives 60 s, is single use and is useless without the verifier. The old desktop
`redirect_uri` start answers 400 `OIDC_CLIENT_OUTDATED`; the Android app no longer accepts tokens
from a deep link. It looks at `kaiku://auth/callback` only while a sign-in it started waits.
The callback carries no value of the flow, so the app cannot tell whose it is. Neither an `error=`
nor a code the server refuses ends the wait; only a code the server takes for the verifier does, or
10 minutes, another way of signing in, or leaving the sign-in screen, which also stop a code that is
just being redeemed. Codes are tried in the order they came, at most 8 wait. A known `error=` code shows its
text, any other one a fixed sentence. A callback while nothing waits is dropped.

### 7.5 Passkey sign-in (F1) → full

Common profile (`passkeys/rp.rs`, `webauthn-rs =0.5.5`): RP ID = host of `PUBLIC_URL`; the raw
`clientDataJSON.origin` must equal an allowed origin **as a string** (Android `apk-key-hash`
origins first, then the web origin; never `tauri://localhost` or `tauri.localhost`) before the
crate verifies; UV must be set (UV=0 refused); the BE flag must equal the stored value;
`allowCredentials` is empty (discoverable), so a request never reveals whether a user exists.
Registration: `residentKey: required`, UV required, attestation `none`, `excludeCredentials`,
`credProps` (`rk: false` → `PASSKEY_NOT_DISCOVERABLE`). Ceremonies live 300 s in Valkey, single use.
At most 10 active passkeys per account.

**Web and Android** (`POST /auth/passkeys/login/{start,finish}`):

```mermaid
sequenceDiagram
    participant C as Browser / Android app
    participant A as Authenticator (platform, phone via hybrid, security key, Credential Manager)
    participant S as Server
    C->>S: POST /auth/passkeys/login/start
    S-->>C: {ceremony_id, options}
    C->>A: navigator.credentials.get / Credential Manager (options JSON)
    A-->>C: assertion (UV)
    C->>S: POST /auth/passkeys/login/finish {ceremony_id, credential, username|null}
    S->>S: exact origin, RP ID hash, UV, BE, challenge, signature, counter = signal
    S-->>C: 200 AuthResponse (full, passkey) [web origin: refresh cookie, Android origin: body]
```

The verified origin of the assertion decides between the two (and the session's client class), not
the `X-Kaiku-Client` header.

The browser login page also runs conditional mediation (autofill) in the user-name field. Android
requests carry `X-Kaiku-Client: android` and need `assetlinks.json`; there is no Custom Tab
fallback in v1.0.

**Android: the site is checked before Credential Manager.** Every passkey call of the Android app
(sign-in, step-up, adding a passkey, and the removal signals) goes through one check: the request's
RP ID must be **exactly** the host of the server the app is set up for. No parent domain counts
(a Kaiku server never uses one), so public suffixes such as `co.uk` or `github.io` never match.
The RP ID must already be canonical: lower-case ASCII letters, digits, `-` and `.`, no empty label,
no trailing dot, no port, or an IP address equal to the host. Nothing is converted, so upper case,
Unicode spellings and invisible characters are refused; a server with an internationalised name
sends its RP ID in punycode (the server takes it from its parsed `PUBLIC_URL`). Sign-in and step-up
read the RP ID only from a string `rpId`, creation only from a string `rp.id`, and the request is
passed on as it was parsed, so the checked value is the only one in it. A refused request never
reaches Credential Manager; the app says the request is for a different website and sends nothing.
Side effect: an app set up with another address for the server than the `PUBLIC_URL` host (for
example a second DNS name) gets that message for passkeys and must use the public address.

**Desktop: system-browser hand-off** (C29, F1 rev 4). The desktop app never runs WebAuthn itself
(no Tauri webview can assert for the server's RP ID) and never registers passkeys.

```mermaid
sequenceDiagram
    participant D as Desktop app (Rust)
    participant B as System browser
    participant S as Server
    D->>D: bind 127.0.0.1:0 → port P, draw callback_path (32 bytes) and verifier
    D->>S: POST /auth/passkeys/desktop/flows (X-Kaiku-Client: desktop) {purpose: sign_in|step_up, action, target, username|null, loopback_port: P, callback_path, client_challenge}
    S-->>D: 201 {flow_id, url = PUBLIC_URL/auth/passkeys/desktop/{flow_id}, expires_at}
    D->>D: check url is the server's own ceremony page
    D->>B: open url (system browser or the chosen one)
    B->>S: GET ceremony page (names the purpose, "If someone sent you this link, close this page")
    B->>S: POST …/{flow_id}/options (on a button press)
    B->>B: WebAuthn get (UV)
    B->>S: POST …/{flow_id}/finish (form field credential)
    S->>S: verify, sign_in with username: same account, else PASSKEY_USER_MISMATCH and no result
    S-->>B: hand-off page (no-store, no-referrer, CSP form-action 127.0.0.1 =P/callback/path)
    B->>D: auto-submitted form POST {flow_id, code | error}
    D-->>B: 200 "You can close this page"
    D->>S: POST /auth/passkeys/desktop/redeem {flow_id, code, verifier} (step_up: + bearer)
    S->>S: re-check account, passkey (and the starting session for step_up)
    S-->>D: sign_in: AuthResponse (full) + purpose + user_id / step_up: {purpose, user_id, grant}
```

- The flow lives 600 s; the pending result 60 s. The code is a fresh 256-bit value, stored hashed,
  never rendered, logged, or put into an address bar, redirect or any API or polling response. Any
  redeem failure (including flow id + verifier without the code) → 400 `PASSKEY_HANDOFF_INVALID`
  and spends the code.
- The listener answers exactly `POST /callback/<callback_path>` with `Host: 127.0.0.1:P` and a body
  naming its `flow_id`; anything else gets 204 with nothing echoed, and it keeps listening (at most
  16 connections at once).
- The form POST ships; the `fetch()` fallback of the spec does not (it prompts in Chrome and
  Firefox and is blocked as mixed content in Safari).
- The app adopts the tokens only if `/auth/me` is the redeemed `user_id` (`ACCOUNT_MISMATCH`
  otherwise, and the minted session is ended).

Why a forwarded link gains nothing: the victim's genuine assertion produces a code that lands on
the victim's own loopback in a POST body; nothing takes effect before redemption with the
verifier, which only the starting app holds.

### 7.6 Device-key sign-in → full

A key device signs itself in after a lapse (7 days unused, the 90-day cap, a plain sign-out) and
after a new enrolment:

```mermaid
sequenceDiagram
    participant P as Key phone
    participant S as Server
    P->>S: POST /auth/device-login/challenge {user_id, device_id}
    S-->>P: 201 ApprovalChallenge (device_login, 120 s, context client_class android)
    P->>P: check prefix + context, UV, sign (response empty)
    P->>S: POST /auth/device-login {challenge_id, signature}
    S->>S: lock account → device row → challenge, device active, account not banned
    S->>S: end the device's older sessions (superseded), mint full android session
    S-->>P: 200 AuthResponse (full, device_key)
    S-)P: sign_in notice
```

Errors: 404 `KEY_DEVICE_UNKNOWN` (also the system account), 403 `KEY_DEVICE_REVOKED` (the app deletes
its key and shows setup), 403 `ACCOUNT_BANNED`, 409 `KEY_DEVICE_PENDING {ready_at}`. A wrong
signature does not spend the challenge. Rate class `AUTH_FLOW`, never IP-blocked.

**Code note:** C26 lists `auth_methods` in the device-login `AuthResponse`; the code follows C27,
where `AuthResponse` gains only `session_id`, `assurance` and `absolute_expires_at`. The methods are
on `GET /auth/me` → `session.auth_methods`.

## 8. Enrolment (SM2)

One mechanism enrols a key device or passkey for every issuer.

| Variant | Issued by | Precondition | Code typed on | Result |
|---|---|---|---|---|
| `own` | an active key device (`POST /auth/enrollments`) or a full PC session | key device: `device_stepup` for `enrollment.issue`, `may_approve` on; PC: a passkey grant, consumed at issue and recorded with its session and passkey | the issuing screen (key device: an `enroll` approval with UV; PC: `…/{id}/confirm`) | active |
| `admin` | an admin's own active key device (`POST /api/admin/users/{id}/enrollments`) | `admin.enrollment.issue` step-up per code; target ≠ the admin; claimant check; existing account: no open request and an independent canceller | the issuing key device, `enroll` approval with UV | active for a new account, else pending + admin request |
| `request` | a `ready` account request (`/auth/account-requests/current/enrollments`) | the request secret | the request client | pending until "Finish" |
| `registration` | a registration ticket (`/auth/registration/enrollments`) | ticket ≤ 30 min old and unbound | the ticket client | active |
| `cli` | `kaiku-admin enroll` | root on the host | the CLI | active |

```mermaid
stateDiagram-v2
    [*] --> issued: issue (setup token 256-bit, 10 min, ≤ 5 open per issuer)
    issued --> issued: open / pop-challenge (consume nothing)
    issued --> claimed: claim (attestation + enroll_pop) or browser passkey, code to the claimer only
    issued --> done: own-client registration (request or ticket secret), no code
    claimed --> done: right code within 5 min, issuer still valid
    claimed --> claimed: wrong code (tries_left)
    claimed --> failed: third wrong code
    issued --> cancelled: issuer / any admin (admin) / request cancel
    claimed --> cancelled
    issued --> expired: timer, or the issuer is no longer valid
    claimed --> expired
```

New-device routes (public, rate class `AUTH_FLOW`):

- `POST /auth/enrollments/open {setup_token}` → `{server_name, enrollment_nonce, expires_at}`;
  consumes nothing, takes no lock (a POST so the token stays out of URLs and logs);
- `POST /auth/enrollments/pop-challenge {setup_token, device_id, public_key}` → the `enroll_pop`
  challenge and the subject's name; one live challenge per enrolment;
- `POST /auth/enrollments/claim {setup_token, challenge_id, signature, public_key,
  attestation_chain, label, uv_class, api_level}` → `{enrollment_id, state: claimed, code,
  code_expires_at, claim_secret}`, or, with the issuing client's own request secret or ticket,
  `{state: done, authenticator_state, ready_at}` without a code;
- `POST /auth/enrollments/status {enrollment_id, claim_secret, wait: 0..25}` (browser: the
  `__Secure-kaiku_enroll` cookie) → `{state, authenticator_state, ready_at, enrollment_id}`; 404
  only for an unknown id or a wrong secret; the answer is the stored state; `expired` is stored
  and final: no later confirmation of the enrolment can succeed; the call records it for a
  `claimed` enrolment whose code time is over; it does not wait for the enrolment row while a
  confirmation or the sweep holds it: the answer then stays `claimed`, and afterwards is the state
  stored then (`done` if the confirmation succeeded, otherwise for example `failed` or
  `cancelled`), or `expired` if the enrolment is then still `claimed` and past its code time;
- browser passkey claims: `POST /auth/enrollments/passkey/{start,finish}`.

Setup link: `{PUBLIC_URL}/setup#v=1&t=<b64u token>`; the token is in the fragment, so neither the
server nor a link preview receives it. On a phone the `/setup` page offers "Open in Kaiku"
(`intent://setup/v1?o=…&t=…`, bound to the Kaiku package, with `S.browser_fallback_url` =
`{PUBLIC_URL}/setup?app=missing`, which carries no token and shows the "you need the app" text);
App Links only for hosts in the build's `kaikuAppLinkHosts`.

**One setup per Android app.** The app has one setup, owned by one process-wide object; the scanner
screen ("Set up this phone"), the screen a setup link opens and the waiting screen are views of it and
hold no setup of their own. From the moment a link is accepted until that setup ends (finished,
stopped, failed, or the waiting screen reporting that the setup is over),
every other setup link is not used: the app does not navigate for it and the screen showing the setup
says "Another setup link was opened. It was not used …". This holds for the same server or another,
tied to a server or not, whatever step is shown, the waiting screen included. The same link delivered
again changes nothing. Once the setup has ended on any screen, a link opened again starts (one
delivery is one start). The same setup code is the same link however it arrived (scanned, or opened
as a link). While a claim of this phone is stored and not yet decided by its server, a link is never
a new setup: the stored claim is checked first, and only if that check gives the claim up does the
link that was opened start. An opened link is judged against what is stored and what the setup
holds when it arrives, also at a cold start before any screen exists; a link already accepted and on
its way to the setup screen keeps its place (a later one is noted), and a link that arrives while the
key data cannot be read is only kept and judged once "Try again" has read it. Every request of a
setup takes the code and the server from the one accepted link, with absolute addresses, and its
challenges are checked against that server. A setup never reads or changes the app's saved server
address: the address follows the key only when the key signs in (the device-key sign-in sets it), so
a setup that is stopped, interrupted or never comes back leaves the sign-in where it was, also across
a restart. A registration likewise fixes its server before it sends anything; its ticket is kept with
that server and never goes to another one. The "server address" screen is the only place that writes
the saved server: it refuses while a key record is stored or cannot be read, the app is tied to a
server, a setup is held, or a registration is on its way ("This phone is a Kaiku key for the server
it has now, or is being set up as one"), asked again right before it writes. Requests about a key
never depend on the saved server anyway: each names the record's own server, and device signatures
are pinned to it. The signed claim, the device-key sign-in, the answers to challenges and the
registration are never sent again by the app's HTTP stack when an answer is lost or unclear. The
one exception: a signed answer refused with 401 because the session had expired is sent once more
after the session was renewed successfully (the server refused the first one before acting on it).

**The key record and the key: compare-and-set.** The phone keeps one record (server, account, key
device id, enrolment id, the key's id = SHA-256 of its public key, the setup that made it, the
install id it was claimed under, phase `CLAIMING` → `CLAIMED` → `PENDING` / `ACTIVE`) and one key
under one Keystore alias. Both are reached
through one component, and every change names what it expects: a key is made only while no record is
stored (a key without a record is an unclaimed left-over and is deleted first; a new alias whose
certificate cannot be read back is deleted again); the first record is written only where none is
stored and the alias holds that record's key; a record is replaced or forgotten only by a caller
holding that very record (all of the fields above), and its key is deleted only if the alias holds
it; a signature is made only with the key the caller names (another key in the alias → nothing is
signed, and nothing is forgotten). A write that does not reach storage is an error to the caller and
changes nothing. A record that cannot be read (a Keystore failure, a damaged value) is "unreadable",
not "absent": until it can be read the app restores no stored session, starts no setup, deletes no
key, and shows one screen with "Try again" and, in plain words, the last resort (Android's "Clear
storage" for the app; "if this phone is your only key, ask your admin first"). A setup link the app
was opened with is kept in memory and goes to the setup screen once "Try again" worked.

**The stored session.** Tokens and server address are encrypted under a Keystore key and kept in
memory once read, as one state that is replaced as a whole. Only a value that is damaged (found so
twice in a row) deletes the tokens, and the person is asked to sign in again. After any other failure,
a storage key that Android does not find included, nothing is deleted: the app shows the same kind of
screen as for an unreadable key record and reads again by itself after 0.2 s, 0.5 s and 1.5 s. A new
storage key is made only while nothing encrypted is stored. A write that fails leaves what was stored
as it was. A new session counts as signed in only once it is stored; otherwise it is ended on the
server. Tokens renewed by a refresh are used even if they could not be written yet. The write is tried
again every 5 s (after 20 tries every 30 s), before every request and when the app goes to the
background. A refresh goes to the server its token was read with, and nowhere if that session is
signed out or no server is known. A sign-out whose removal did not reach storage is over for the running
app. The removal is tried again at the same pace, any other write carries it out too, and a note lets
the next start remove the tokens before anything reads them and end the session on the server again.
While that start cannot read the store, it deletes nothing and hands out nothing, and looks again. If
not even the note could be written and the app ends before a later try works, the next start finds
the old tokens; the server has ended that session if the phone was online at the sign-out.

**The WebSocket** follows no redirect. Only a close with 1008 after the `authenticate` frame counts as a
refused session (after three in a row the app signs out the ordinary way); any HTTP answer to the
upgrade, 401 and 403 included, is a failed connect and is tried again.

The server lists a key device by account and install id (`device_id`), which the app also uses for
push and keeps outside the key record. The record names the id it was claimed under, and every
question about that key device (the probe, the device-key sign-in, the removal, step-up and
confirmations) uses the record's id, whatever id the app has later; a record never changes the id it
names. A record written by an earlier version takes the id the app has kept at the next start of the
app; when the app has kept none (a new one would have to be made, which the server never heard of),
the record notes that its id is lost, for good, and no "no key device" answer forgets that key.

**Which server answers make the phone forget its key.** One table, one function; the request must
have gone to the record's own server over https, and the answer forgets only a record in the phase it
can speak about and only if that record is still the stored one. Anything not listed (another status
with a listed code, an unknown code, an unreadable body) keeps the key.

| Request | Answer | Effect |
|---|---|---|
| `POST /auth/device-login/challenge`, `POST /auth/device-login`, `DELETE /api/approval-devices/{id}` | 404 `KEY_DEVICE_UNKNOWN`, 403 `KEY_DEVICE_REVOKED` | an active or pending key device is forgotten (not one whose install id is lost, nor one that took the probe's word only provisionally); an unfinished claim only as described below |
| `DELETE /api/approval-devices/{id}` | 200 | forgotten (the person removed this phone) |
| step-up challenge and answer | any | never forgets |
| `POST /auth/enrollments/claim` | 400 `VALIDATION_ERROR`, 400 `SIGNATURE_INVALID`, 400 `DEVICE_UNSUITABLE`, 404 `APPROVAL_NOT_FOUND`, 410 `APPROVAL_EXPIRED` | the claim is refused for good and nothing was stored for its key: its record is forgotten |
| `POST /auth/enrollments/claim` | 409 `ENROLLMENT_ALREADY_CLAIMED`, 404 `ENROLLMENT_TOKEN_INVALID`, 409 `APPROVAL_STATE`, 409 `ENROLLMENT_STATE` | undecided (it may be this phone's own claim, stored when its answer was lost): the key stays and the claim is checked |
| `POST /auth/enrollments/claim` | anything else, no answer within 30 s | the key stays, the record stays `CLAIMING`; "Try again" checks the claim |
| claim check (`POST /auth/enrollments/pop-challenge` for the same link and key) | 201 with a new challenge (not the one the claim answered) of this very enrolment and key | the enrolment is still open and every earlier claim of it is void: the `CLAIMING` record is forgotten |
| claim check | 404 `ENROLLMENT_TOKEN_INVALID` | the enrolment is not known any more: the key device is asked; this alone forgets nothing |
| claim check | 409 `ENROLLMENT_ALREADY_CLAIMED` | a claim is stored: the key device is asked after this answer; "no key device" then forgets a record whose own claim never got its answer (`CLAIMING`), at once |
| claim check | anything else | the key stays |
| `POST /auth/enrollments/status` | 200 with `cancelled` / `failed`, asked for the record's enrolment | a claim waiting for its code is forgotten (both are states the server has stored) |
| `POST /auth/enrollments/status` | 200 with `expired` | the code has run out: this alone forgets nothing (the server works it out from its clock, also while a confirmation sent just in time is still being stored); the screen says so and the key device is asked, as described below |
| `POST /auth/enrollments/status` | 404 `ENROLLMENT_TOKEN_INVALID` | the enrolment is not known any more: the key device is asked; this alone forgets nothing |
| `POST /auth/enrollments/status` | anything else | the key stays; the wait goes on |

Taken together, the phone forgets a key or a record only in these cases: (1) the five refusals of
the claim; (2) the claim check's new challenge for this enrolment and key, other than the one the claim
answered (the earlier claim can no longer land); (3) the lost-claim rule below; (4) a stored `cancelled` or `failed` of the enrolment;
(5) an unfinished claim once its time is over by the server's and the phone's measure (for a code
that ran out: its expiry plus 2 minutes on the server's clock, and at least the server's code lifetime
plus 2 minutes on the phone's) and a later
probe still finds no key device; (6) "no key device" or "removed" for an active or pending key device
(not one that took the probe's word only provisionally, not one whose install id is lost or was
never recorded); (7) the
answer to its own removal; (8) Android invalidated the key; (9) the person discarded a setup that can
never finish.

A claim is sent once per challenge and never again. Checking a claim whose answer is not known asks
for a new `enroll_pop` challenge for the same link and key: the server gives it only while the
enrolment is still open, under the enrolment's lock, and voids every earlier challenge, so the old
claim can no longer be stored (the phone drops that record and starts the same link again, or the
link that was opened meanwhile). A claim answer is taken only if it is this claim's: for the
enrolment the claim was made for, of the kind the claim gets (a code for a link or a scanned code,
"done" for the app's own registration), with every part; any other answer leaves the stored claim as
it was, to be checked like a lost one. The key record is created under the same lock as a session
install, after checking again that no other person and no other server is signed in; otherwise the
new key is dropped and no claim is sent. A status `done` counts by the key device's state: `active`
or `pending` as said; `revoked` counts as made and removed since (the final sign-in is refused and ends
the setup as a removed key); none or an unknown state leaves the claim and its secret as they are, and
the key-device probe decides.

"Already claimed" is said under the same lock, so a claim is stored by then. The phone then asks the
key-device probe, and only a probe sent after that answer counts: active or pending → the claim had
landed (a claim of the app's own registration makes the key device in the same step) and the setup
goes on with the same key; "no key device" → the record is forgotten at once and the screen says
"This setup code was already used. Ask for a new one." Nothing can come of such a claim: the phone
never received its answer (the record is still `CLAIMING`, and a code is put on the screen only
after its arrival was stored as `CLAIMED`), so a code the claim may have got was never shown and
nobody can confirm it; or another phone holds the link. All three parts are needed: a record whose
code was received (`CLAIMED`) waits for its enrolment's own word, any other answer of the claim check
keeps the key, and a probe that was sent before the claim check answered proves nothing. A fresh link
opened while such a claim is stored starts by itself once the claim is given up.

Otherwise (without the link, after a restart, for a code that ran out, or for an enrolment the server
no longer knows) only the probe is left, and "no key device" or "not known" is never final by itself.
An unfinished claim is given up on it only when all three hold: the server's own time (the answer's
`Date`) is past the claim's time with its margin; the phone's running time is past the same span
(measured with the phone's running time and its boot count, so setting the clock changes nothing and a
restart of the phone counts from its new start, never shortening it); and a probe sent after both
were found still says "no key device". For a code that arrived with the server's time, the span is the
code's own: its expiry plus 2 minutes on the server's clock, and on the phone's running time since it
arrived the server's code lifetime (5 minutes) or its remaining life by the answer's `Date`, whichever
is longer, plus 2 minutes (a `Date` that runs ahead never shortens the wait; the 2 minutes cover a
confirmation that passed the server's expiry check just in time and is stored late). A confirmation
stored more than 2 minutes after its expiry check, while the server still answers, is a known limit:
it would leave a key device on the account whose key the phone has already let go; the next setup of
the same phone replaces it, or the phone is removed from the account. Against a server that stores
`expired` under the enrolment's lock, a status `expired` is final and this cannot happen. The probe
is reached in other ways too; two of them follow a final fact on the server (for the phone's own
enrolment id and secret, a status 404 comes only for an enrolment that ended at least 30 days ago and
was deleted; `done` is already stored). For a claim without an answer it stays the claim's longest
life: the challenge's expiry plus 10 minutes on the server's clock, and 25 minutes since the claim was
recorded on the phone's running time. For a code that came without the server's time the two clocks
are counted separately: on the server's clock its expiry plus 2 minutes, on the phone's running time
25 minutes since the claim was recorded. A
registration that completes by itself and whose claim answer was lost, restored without its link, is
given up after these margins with no answer about its enrolment; a claim stored later than that
leaves a key device without its key, also against such a server (a known limit). Until then the key stays, the screen
says what is going on ("The setup code has run out. Kaiku keeps this phone's key for about N more min
…" for a code that ran out), and the phone asks again by itself ("Try again" asks at once): a
confirmation that was stored late is taken over. A setup link for the same server opened meanwhile is
kept (the newest, in memory) and started once the earlier setup has ended; a code given up this way
ends with "The setup code was not confirmed in time. Ask for a new setup code." The probe identifies account and install, not the key: "active" or
"pending" from it is taken only provisionally, until a signature of this key was accepted by the
device-key sign-in. If the server refuses that signature (its 400 `SIGNATURE_INVALID` to the signed
sign-in; the same code at the challenge or with another status changes nothing), the record goes back
to the claim it was and never takes that word again; the screen says the server holds a different key
for this phone. If the server says instead that this install has no key device (404
`KEY_DEVICE_UNKNOWN` or 403 `KEY_DEVICE_REVOKED`), the record goes back the same way, and the screen
says that the server does not have this phone as a key (removed, or its setup never finished) and
that it has to be set up again with a new setup link or code. There is no public route to ask whether a given public key is the one
claimed for an enrolment.

**A setup whose server cannot be asked.** A stored setup is given up only on its server's word, so a
server that is gone for good, cannot be reached from this phone, or answers without a usable `Date`
would leave it stored and every other link unused. What the phone does about that is graded, and
never rests on one failed request:

- A question that gets no answer of the server itself is said on the screen ("Kaiku could not ask the
  server about this setup …", with "Try again") and noted with the key record: on how many separate
  occasions since its server last answered (failed questions less than an hour apart are one
  occasion). Only an error status (400 to 599) with an error code of the server's own form (letters,
  digits and underscores, not empty) is the server's answer (the probe takes `KEY_DEVICE_PENDING`
  with a ready time as "pending" under any status); no connection, a timeout, a redirect, an
  empty code, or a page or gateway in front of the server with a code of another form is none. Any
  such answer, a refusal, "too many requests" or "no key device" without a `Date` included, and the
  probe's "active" or "pending" (also when the record does not take it), deletes the note before the
  phone acts on what it says. If deleting it cannot be stored, the app keeps
  in memory that the server answered: until then the stored notes do not count, and the next
  unanswered question starts the count anew. After the app's process has ended, the stored notes
  count again.
- The silence counts as lasting only after at least three separate occasions with at least 24 hours
  between the first and the latest, both measured with the phone's running time (setting the clock
  changes nothing; a restart of the phone counts only the time since). A phone opened once without a connection, or while the server restarts,
  shows nothing more than the first line, however old the setup is.
- Once it has lasted, a record whose code was shown (`CLAIMED`), a waiting key device (`PENDING`) and
  a claim of the app's own registration get the last resort in words: Android's "Clear storage" for
  the app, only if the server no longer exists or the admin says so, and that an admin then has to
  remove this phone on the server if the setup was finished there. No button deletes such a key: the
  server may have made it a key device, or may still.
- Only a claim that needs a code and never got its answer (`CLAIMING`, recorded as a code claim) can
  be discarded on the phone: no code of it was ever shown, so it can never complete, whatever the
  server holds. "Discard this unfinished setup" is offered for it once the silence has lasted and the
  claim's own time is long past too (90 minutes after it was recorded, by the phone's running time). The
  question before it says what was checked and what it means. It is the person's decision, not a
  server answer; it is checked again by what is stored when it is confirmed, and the storage layer
  refuses it for every other kind of record.
- "Confirm it's you" notes the same for an active key (the probe at each open of the screen) and,
  once the silence has lasted, names the last resort in words. Nothing there deletes the key. The
  probe's "no key device" takes the notes back too, also when the phone keeps the key. The
  device sign-in and the removal take the notes back whenever the server answered itself (a
  challenge of the key's server that passed its checks, also when the prompt is then cancelled; an
  accepted sign-in; or a refusal with the server's own code), and the words go once the notes no
  longer count, at the end of the sign-in or the removal: what the phone decides by itself before
  such an answer (no connection, its own time limit, another server, a lost install id, a challenge
  it refused) leaves them.

The signed claim and the final device-key sign-in are not interrupted by a link, Back or Cancel. The
claim's answer counts as not known after 30 s; the screen leaves the final sign-in after 180 s
("took too long"), and a sign-in stopped then finishes ending a session it made but did not install
without the screen waiting for it. A sign-in that got through just as that limit hit counts as the
setup's end only if the app's session is the very one that sign-in installed (the device sign-in
reports it); a session of the same account that came in another way while the prompt was open does
not finish the setup, and the step ends as "took too long".

**Device-key sign-in on Android.** Both requests go to the server of the key record captured at the
start, whatever server is configured. The session is installed only while that record is still the
stored one, and the sign-in is reported as done only after the record took it; a key forgotten or
replaced meanwhile never ends as "signed in", and only the session this sign-in installed is ended
then, never a newer one.

**Removing a signed-out key phone ("Use another account").** `key_device.remove` needs a session,
and the phone has none. The removal makes one for itself: a device-key sign-in on the key's server
whose tokens exist only inside that one operation, in memory. They are never written to storage,
never become the app's sign-in, and the connection, push registration and token renewal never see
them. With them, on requests that name their server and carry that bearer explicitly, the operation
reads the account, asks for and answers the `key_device.remove` step-up, and deletes the key device.
The phone counts as removed only on the contract's own answer to that request: 200 with this very key
device, in state `revoked`; a success without it decides nothing. A key that is a key device only by
the server's word about this install is noted as one for good once the server accepted its sign-in;
if that note cannot be stored, nothing is removed (no step-up, no removal request), the session ends,
and the screen says the phone is still a key. If the server removed the phone but the phone cannot
clear its record, the screen says the phone is no longer a key; the next "Use another account" is
answered as for a removed key, and the phone forgets the record then, once it can save again (while it
still cannot, that tap says the same again). A record that changed after the accepted sign-in is
another one: nothing is removed, and the screen shows the general failure, not a storage failure. If
the server refuses the signature of such a provisional key, or says its key device is gone, the record
goes back to the setup it came from, as after the device sign-in (with the same two texts), and the
phone belongs to that setup's waiting screen. The server drops the phone's push
subscription with the removal; the operation then drops what the phone itself keeps of that
registration, without a request to the server, only for the removed account and only while no session
is current. While no session is current, the same drop follows every forgetting of a key device
(active or waiting) on the server's word: the removal finding the key already gone, "Confirm it's
you" finding it removed when it opens, a device sign-in answered as removed, a setup link opened on
a signed-out key phone whose key the server no longer has, and the waiting screen finding its key
device gone. The signed-in removal needs no drop: the sign-out that follows it unregisters push and
clears what the phone keeps of it (except when the phone could not save the removal; see below).
Forgetting a setup that never became a key device drops nothing (the server held no subscription
for it). The drop runs on the push registrar's own scope: the caller's result does not wait for it,
and it waits for a registration pass that is running. When it runs it does nothing while a session
is current: a sign-in of the same account that completes before the drop has run, or a renewal with
the key that finds the key removed, keeps the kept registration, and that account can then be
without notifications on this phone until the app registers again (the next registration pass after
the kept registration is a day old does that; one runs at every sign-in from a signed-out state and
when the app's process starts). A drop that has not run when the app's process ends is lost, with
the same effect. The drop matches a kept registration by the account's id alone, not by the server's
address.
However it ends (removed, refused, cancelled, its screen gone), nothing of it is stored, so there is
nothing to clean up at the next start and an ordinary sign-in made meanwhile is not affected. Unless
the server ended that session with the removal, the operation revokes it best effort (10 s) on the
application's scope. If the app is killed half way, that session stays valid on the server until it
runs out; no client holds its tokens. The operation on the phone is bounded at 5 minutes; the session
it made ends when the server expires or revokes it. An app updated from a version that
stored such a session removes it from storage at its first start, before anything reads it: one step
reads the left-over flag and the key record and clears the session and then the flag, each clear
tried twice. Until that step has found everything settled (a part that cannot be read, or a clear
that did not reach storage, keeps it open) nothing restores or reads the stored session, background
work included, and nobody can sign in, so a flag left behind can only ever clear that same left-over.

**Signed-in removal ("Sign out and remove this phone", or "Use another account" while signed in).**
After the `key_device.remove` step-up with the phone's key was granted, a key that is a key device only
by the server's word about this install is noted as one for good before the removal request; if that
note cannot be stored, nothing is removed (the same rule as above): "Confirm it's you" says the phone
is still a key, with the same text as above; the security settings show their general failure text,
since that text names the other screen's button. A record that changed meanwhile is not removed or
forgotten. The removal's answer is then settled on the noted record. When the server confirmed the
removal of this very record but the phone cannot save that, the app signs out the plain way (the key
record and the kept push registration stay), which takes it from the security settings to "Confirm
it's you". Once the phone can save again, the next opening or use of "Confirm it's you" clears both
and says the phone is no longer a key.

**Added through (parent).** Every new key device and passkey records which of the account's own
strong authenticators let it in, in `added_by_type`/`added_by_id` (`approval_devices`, `passkeys`;
`auth/added_by.rs`): an `own` set-up records its issuer (the issuing key device; from a PC session,
the passkey whose step-up was consumed at issue, `issuer_passkey_id`), a passkey added in a full
session records the producer of the consumed `passkey.add` grant, and every other variant
(`admin` for a new or an existing account, `request`, `registration`, `cli`) records `none`. Rows
from before this was recorded keep NULL ("not known"), unless the upgrade found their set-up row
(ended set-ups are deleted after 30 days); key devices that were not added through another
authenticator (`enrolled_via` other than `own`) record `none`. There is no foreign key (the parent
may be in either table).

The issuing screen names the claimer as "a device calling itself '<label>'" because the label is
self-reported. The 256-bit token is the binding secret; the 6-digit code only checks that the
claiming device is the one in front of the person at the issuing screen.

## 9. Step-up grants

A grant (`step_up_grants`) is `{sid, action, target_hash, via: passkey|device, authenticator,
expires_at ≤ 300 s, used_at}`. `target` is a canonical string: a lowercase UUID, the literal
`others`, or `""`; `target_hash = SHA-256(lp(target))`. Only a passkey assertion by a passkey of the
session's account (`POST /auth/passkeys/step-up/{start,finish}`, or the desktop flow) or a
`device_stepup` signature by the session's own key device (`POST /api/approvals/step-up {action,
target}` then `…/answer`) produce one. `grant_tx` refuses a grant whose authenticator is not active
or not the caller's. At use the server re-checks that the session is live and full, the
authenticator still active, and action and target match, and consumes the grant in the action's
transaction. A passkey sign-in is never a step-up; a device grant is bound to the phone's own
session and cannot authorise a PC session.

| Action | Target | Consumed by |
|---|---|---|
| `passkey.add` | – | `POST /auth/passkeys/register/*` (peeked at start, consumed at finish) |
| `passkey.remove` | passkey id | `DELETE /auth/passkeys/{id}` |
| `key_device.remove` | key device id | `DELETE /api/approval-devices/{id}` |
| `enrollment.issue` | – | `POST /auth/enrollments` (`own`) |
| `password.set` / `password.remove` | – | `POST` / `DELETE /auth/me/password` |
| `totp.set` / `totp.remove` | – | `/auth/mfa/setup` (peek) + `/auth/mfa/verify` / `/auth/mfa/disable` |
| `recovery_codes.create` | – | `POST /auth/recovery-codes` |
| `identity.link` / `identity.unlink` | – / identity id | `/auth/me/identities/authorize/{provider}` / `DELETE /auth/me/identities/{id}` |
| `sessions.end` | session id or `others` | `DELETE /auth/sessions/{id}`, `DELETE /auth/sessions` |
| `recovery_contact.set` | contact id, `""` to remove | `PUT` / `DELETE /api/me/recovery-contact` |
| `request.cancel` | request id | `POST /api/account-requests/{id}/cancel` |
| `event.repudiate` | security event id | `POST /api/me/security-events/{id}/repudiate` |
| `account.delete` | – | `POST /api/me/delete-account` |
| `admin.elevate` | – | `POST /api/admin/elevate` (15-min window) |
| `admin.enrollment.issue` | subject user id | `POST /api/admin/users/{user_id}/enrollments` (one per code) |
| `admin.authenticator.remove` | key device or passkey id | `POST /api/admin/users/{user_id}/authenticators/{id}/remove` |
| `admin.may_approve` | user id | `PUT /api/admin/users/{user_id}/may-approve` |
| `admin.factor.set_state` | user id | `PUT /api/admin/users/{user_id}/factors` |
| `admin.recovery_contact.set` | user id | `PUT /api/admin/users/{user_id}/recovery-contact` |

**A new authenticator does not act against older ones.** After the grant is consumed, in the same
transaction, `strong::ensure_settled` looks at the authenticator that produced it (`grant.by`, a key
device or a passkey). It refuses with 403 `AUTHENTICATOR_TOO_NEW {allowed_at}` when all of these hold:

1. the producer was created less than `ACCOUNT_REQUEST_DELAY_HOURS` ago (row `created_at`, compared
   with the database clock; `allowed_at` = `created_at` + the delay);
2. the account has another **active** key device or passkey created before the producer;
3. for `key_device.remove` and `passkey.remove` only: the target was created before the producer.

It runs on `key_device.remove`, `passkey.remove`, `recovery_codes.create`, `password.set`,
`password.remove`, `totp.set` (at `/auth/mfa/setup` too, so the user hears it before scanning, and at
the peek of `/auth/mfa/verify`, before the code is spent) and `totp.remove`. When several open grants
exist for the same session, action and target, the newest is used, so a confirmation with an older
authenticator after a refusal counts at once. The refusal rolls the transaction back, so the grant
is not used up. Removing itself or a younger authenticator, removing an old phone *on* that phone
("Sign out and remove this phone"), and an account's first authenticator are not refused by this
rule; `key_device.remove` and `passkey.remove` still never remove the last strong authenticator (409
`LAST_STRONG_AUTHENTICATOR`). A producer that is not an active authenticator of the account is
refused as a missing grant (`STEP_UP_REQUIRED`), never treated as old. Ages by origin: a phone or
passkey added from a full session or a key phone, at registration, by an admin for a new account or
by `kaiku-admin enroll` is active at once and young for one delay. A device that waited as `pending`
(an account request, an admin setup of an existing account) counts from when it was staged. An
admin's set-up of an existing account is staged when its request starts, so it is settled on
activation as long as `ACCOUNT_REQUEST_DELAY_HOURS` was not raised while the request waited (the
request keeps the time it got at its start; the rule uses the setting as it is now). A phone added
through a request the person started themself is staged only once the request is `ready` (after the
wait), so it counts as new for one delay from then, while an older phone or passkey that was not
named lost stays active. A phone set up again on the same install (a new key) is a new row and is
young again.

"That wasn't me" (`event.repudiate`, owner-rule part 1) follows the same rule: when carrying out the
report would revoke a key device or passkey that is not yet revoked (a `sign_in` by a passkey or key
device, or its `authenticator_added`), `ensure_settled` runs with that authenticator as the target before
anything is written. A young reporter on an account with an older active authenticator cannot have an
older one revoked: 403 `AUTHENTICATOR_TOO_NEW {allowed_at}`, and the whole report is refused (no session
ended, no factor marked, the grant unused). Reports that only end sessions, mark password or TOTP
generations compromised, or revoke a younger authenticator are carried out as before.

**Setting up a phone that replaces an older key.** An `own` set-up (issued from a key phone or from a
full PC session) that replaces a live key device of the account when it completes (as when a phone is
set up again, section 8) acts against that key: `ensure_settled` runs with the issuing phone or passkey as the acting
authenticator and the key to be replaced as the target, once when the claimant asks for its challenge
(`POST /auth/enrollments/pop-challenge`, before a code is shown) and again in the confirming
transaction before anything is revoked. A refusal (403 `AUTHENTICATOR_TOO_NEW {allowed_at}`) revokes
nothing. A settled issuer, a younger key, a new install id, the command line, registration and the
administrator's and account requests' set-ups are not affected (the issuer's own install was never
replaceable). As in every use of the rule, an account without an older *active* phone or passkey is not
held back, so an older key that is still `pending` is replaced then, as before.

Other step-up actions (`sessions.end`, `recovery_contact.set`, `enrollment.issue`,
`identity.link`/`unlink`, `request.cancel`, `account.delete`) do not apply this rule. The admin routes
apply it only on the admin's **own** account, where they do what the owner routes do:
`admin.authenticator.remove` ("Remove device now", target = the authenticator removed) and
`admin.factor.set_state` (no target) pass `ensure_settled` with the authenticator that made the admin
step-up. On another member's account they are unchanged. (Admin set-up codes for the own account are
refused anyway with `ENROLLMENT_TARGET_SELF`.)

`admin.*` actions are refused before anything else for a non-admin (403 `NOT_ADMIN`). Each guarded
action records `step_up_action {action, target_label}` besides its own event. Bodies that still
carry `current_password`, `revoke_others` or a TOTP code have them ignored. `GET /auth/reauth/methods`
→ `{passkey, device}` tells clients which method the account has. The old password + TOTP and OIDC
re-auth paths are removed.

**Code note:** the per-member admin routes (setup codes, Remove device now, `may_approve`, factor
states, admin recovery contact) sit in the *non-elevated* admin group: the server requires an admin,
a full session and the action's own grant, not the 15-minute elevation window. The apps open admin
mode first anyway.

## 10. Account requests (SM3)

```mermaid
stateDiagram-v2
    [*] --> waiting: start (self = recovery or bootstrap, admin = an admin enrolment of an existing account reaches done)
    waiting --> ready: timer at ready_at (self)
    waiting --> completed: timer at ready_at (admin, completion transaction)
    ready --> completed: Finish by the request client (≤ 24 h after ready)
    ready --> expired: 24 h without Finish
    waiting --> cancelled: owner rule / confirmed contact / any admin / CLI
    ready --> cancelled
    waiting --> withdrawn: the request client (self)
    ready --> withdrawn
    waiting --> void: a used generation ended or provider unlinked, all cancellers gone, issuing admin demoted or device revoked, bootstrap used up
    ready --> void
```

**Start** `POST /auth/account-requests` (public, `AUTH_REQUEST_START`):

- recovery: `{username, purpose: recovery, recovery_code, second: password|totp|oidc, lost:
  none|all_key_devices}`. Order: `lost` validated → start budget (3 per delay period) → recovery
  code checked first (one lookup of its keyed hash; invalid → the unknown-user answer, nothing
  counted per account) → the code is consumed and the start counted → the second factor (password `active`;
  TOTP in any state; or a fresh OIDC code with `auth_time` ≤ 300 s, re-checked at redemption and
  after the locks) → failure: 401 `REQUEST_FACTOR_INVALID {recovery_codes_left}`;
- bootstrap (needs `bootstrap_open`): `{username, purpose: bootstrap, first: password|oidc,
  totp_code}`, both factors `active`; failures and a delayed TOTP counter answer the neutral 401 so a
  correct password is not revealed;
- → 201 `{request, request_secret?}` (native body; web cookie `__Secure-kaiku_request`,
  `Path=/auth/account-requests`; native header `X-Kaiku-Request-Secret`). Other refusals: 409
  `ACCOUNT_REQUEST_OPEN`, 409 `NO_INDEPENDENT_CANCELLER`.

**Independent cancellers** (`core::independent_cancellers`), recorded as JSON routes at the start
and re-evaluated live (`route_alive`):

- `admin`: every system admin other than the subject and the requesting admin, who holds an active
  strong authenticator now;
- `contact`: the recovery contact if `confirmed_at + ACCOUNT_REQUEST_DELAY_HOURS ≤ start` and the
  contact holds an active strong authenticator;
- `authenticator`: each active key device and passkey of the account (devices named lost
  included).

Part 2 of the owner rule does not count. No route → refused; a route added later never counts; no
route left → `void`.

**Request client** (request secret): `GET`/`DELETE /auth/account-requests/current` (read /
withdraw). While `ready`: one staged strong authenticator (a phone via `…/current/enrollments`, a
passkey via `…/current/passkey/{start,finish}`, or the Android app's own key by a claim with the
request secret), `PUT …/current/password`, `POST …/current/totp` + `…/totp/verify`, `PUT
…/current/recovery-contact {username}`; staging a new authenticator replaces the previous pending
one. `POST …/current/finish` → `{request, recovery_codes}`; no session is minted.

**Completion transaction** (under the account lock): the request is `completed` *before* its
effects (so the cascades of its own changes cannot void it); generations unchanged and a recorded
route left, else 409 `{state: void}`; then it activates the staged authenticator, applies a staged
password or TOTP (new generation, ends `throttled`/`compromised`), revokes devices named lost,
uses up `bootstrap_open`, replaces (self) or invalidates (admin) the recovery codes, cancels open
child enrolments, and if it named devices lost or changed password or TOTP ends every other session
except those of active key devices not named lost (`request_completed`).

**Owner action rule** (`owner_rule.rs`) for Cancel and "That wasn't me":

1. **Part 1:** a step-up by an active strong authenticator of the account that existed before the
   event and is not its subject (a device named lost still qualifies);
2. **Part 2:** only while the account has **no** active strong authenticator: a live session of the
   account (probation included; for "That wasn't me" created before the event) plus a fresh TOTP code
   (TOTP not `compromised`) or a recovery code, which is consumed. Part 2 never revokes an
   authenticator.

Never from the client that started a request (it may only withdraw) or from anything the event
created. For Cancel, also the confirmed contact and any admin (full session + `request.cancel`) and
the CLI. A wrong part-2 code answers `INVALID_MFA` / `INVALID_CREDENTIALS` as on the sign-in paths.

**Cancel effects:** child enrolment and pending authenticator voided; for `self` the factor
generations it used are marked `compromised` (a factor replaced since is untouched); a report
event names who cancelled. A cancel that loses against completion → 409 `ACCOUNT_REQUEST_COMPLETED`.

**"That wasn't me"** (`POST /api/me/security-events/{id}/repudiate {part2|null}`) on repudiable
events:

| Event | Effects |
|---|---|
| `sign_in` | ends the reported session; revokes the passkey or key device that *signed in* (part 1 only); compromises exactly the password/TOTP generations the sign-in recorded |
| `sign_in_not_finished` | compromises the password generation it recorded |
| `step_up_action` | ends the session that made the change; revokes nothing |
| `authenticator_added` | key device or passkey: revoked (part 1); TOTP: that TOTP generation compromised |
| `password_set`, `password_changed` | the generation it made compromised |

An authenticator that only *approved* the event (a relayed QR, a dictated enrolment code, a step-up)
is never revoked. Every compromise cascades by rule 2, so it can void the owner's own open request;
the event's `actions` carry the warning `voids_own_request` / `voids_own_bootstrap`, which the
clients show first. Result: `{event, ended_session_ids, revoked_authenticator_ids, compromised,
voided_request_ids}`; 403 `REPUDIATE_NOT_ALLOWED`, 409 `EVENT_ALREADY_REPUDIATED`.

**Registration tickets** (F8): `POST /auth/register` → 201 `{user_id, username, ticket_expires_at,
registration_ticket?}` (web: cookie `__Secure-kaiku_ticket`, `Path=/auth/registration`), never a
session. Within 30 minutes the ticket binds one passkey, one key device (setup QR, or the Android
app's own key), or TOTP (only with a password; then the account signs in by F4 and gets
`bootstrap_open`). A bound ticket binds nothing more. Accounts that bind nothing are deleted by the
sweep after 30 minutes. The first admin cannot bind TOTP (403 `TOTP_UNAVAILABLE`). The Android app
fixes the server before it registers and sends the ticket only there, with absolute addresses.

**First account.** While the server has no account of a person (the system account and bots do not
count), `POST /auth/register` needs `setup_code` (the one-time server setup code from the server's
standard output or `kaiku-admin setup-code`; stored only as a keyed hash with a 24-hour expiry);
neither the policy nor the local-accounts switch applies to it. The minute sweep makes a new code
whenever there is no account and no valid code. The account becomes the system
admin and the stored code is cleared in the registration transaction. A missing, wrong or expired
code is 403 `SETUP_CODE_REQUIRED`. With accounts, `setup_code` is ignored. `GET /api/settings` has
`setup_code_required: bool`. A sign-in through single sign-on never creates an
account. New servers start with
the policy `closed`.

## 11. Security events and notices (C28)

`security_events` is append-only (a trigger refuses updates except one-time `delivered_at` /
`repudiated_at`), readable by its subject, with no delete route; each row writes a
`system_audit_log` row `security.<event_type>` in the same transaction.

| Event type | Severity | `details` |
|---|---|---|
| `sign_in` | normal | `{auth_methods, assurance}` (+ recorded factor generations) |
| `sign_in_not_finished`, `second_factor_failed`, `guessing` | normal | `{factor, count}` |
| `approval_reported` | normal | `{attempt_kind}` |
| `authenticator_added` | high for `key_device`/`passkey`, normal for `totp` | `{type}`; TOTP: `generation`, `ended_sessions` |
| `authenticator_removed` | high | `{type, by: self|admin|request|cli}`; a key device or TOTP: `ended_sessions`; a key device or passkey: what was added or set through it (below) |
| `key_invalidated` | high | `{ended_sessions}`; what was added or set through it (below) |
| `recovery_codes_created` | normal | `{}` |
| `password_set`, `password_changed` | normal | `{generation, ended_sessions}` |
| `password_removed` | normal | `{ended_sessions}` |
| `password_throttled`, `totp_throttled` | high | `{cause: guessing}` |
| `password_compromised`, `totp_compromised` | high | `{cause: guessing|report|repudiation|cancel|admin|cli, ended_sessions}` |
| `step_up_action` | normal | `{action, target_label}`; for `identity.unlink` also `ended_sessions` |
| `repudiated` | high | `{event_id}` |
| `request_started`, `request_completed`, `request_cancelled`, `request_withdrawn` | high | `{request_id, purpose, cancelled_by?}` |
| `request_ready_soon`, `request_ready`, `request_expired`, `request_void` | normal | `{request_id, purpose}` |
| `admin_setup` | high | `{mode, admin_user_id, new_account}` |
| `admin_role_granted`, `admin_role_removed` | high | `{by_user_id}` |
| `recovery_contact_named`, `recovery_contact_confirmed`, `recovery_contact_changed` | normal (also to the contact) | `{contact_user_id, previous_contact_user_id?}` |
| `session_ended_reuse`, `session_ended_limit` | normal | `{session_id}` |
| `sessions_ended` | high | `{count, by: admin|cli}` |
| `factor_restored` | high | `{factor, by: admin|cli}` |
| `throttle_reset` | normal | `{factor, by: admin|cli}` |
| `may_approve_changed` | high | `{may_approve, by: admin|cli}` |
| `bootstrap_reminder` | normal | `{}` (every 30 days while `bootstrap_open`) |

**What a removal names.** The removal of a key device or passkey (every path: owner, "Sign out and
remove this phone", key invalidated, "That wasn't me", admin, CLI, a completed request, re-enrolment
of the same install) adds to its event's `details`, each field only when it is not empty. The walk
starts at the removed authenticator and, for a key device, at the keys it replaced: when a set-up
replaces a live key of the same install, the server revokes the old row in that transaction and the
new row records it (`approval_devices.replaces_id`); the walk follows that chain back
transitively. Which live key a set-up replaces follows the install id the claiming phone sends; the
server records the result (`replaces_id`), and the removal lists it under `replaced_keys`. An
install id alone links nothing: a device claimed with an old, removed phone's install id inherits
nothing. From there it follows the recorded
parents down through every state; "the tree" below means all of these rows.

- `removed_was_added_through: {type, id, label, created_at, active}`: the authenticator the removed
  one itself was added through, when recorded (absent for "none" and unknown). A set-up of the same
  install after the old key was already revoked (for example reported invalid) replaces nothing;
  this names what issued it.

- `replaced_keys: [{id, label, created_at, revoked_at}]`: the earlier keys the walk started from
  besides the removed one (the `replaces_id` chain), oldest first. When a set-up replaced an earlier
  key, what was added or set through the earlier key is named too;
- `added_through: [{type, id, label, created_at, through?}]`: every still-`active` authenticator of
  the tree except the starting rows, each once, oldest first; labels at the time of the removal
  (chosen by whoever set the device up, so `created_at` tells equal labels apart). `through:
  {type, id, label}` is the entry's direct parent when that is not the removed authenticator
  itself: an earlier key it replaced, or an authenticator in between;
- `maybe_added_through: [{type, id, label, created_at}]`: every still-`active` authenticator of the
  account outside the tree whose parent is not known (NULL) and that was created at or after the
  earliest starting row. So a notice never claims "nothing was added through it" when that cannot
  be known;
- `recovery_contact_set_through: {user_id, username, by}`: the current recovery contact, when the
  `step_up_action {action: recovery_contact.set}` that set it (same transaction, so its time equals
  `recovery_contact_named_at`) was produced by an authenticator of the tree;
- `password_set_through`, `totp_set_through`, `recovery_codes_set_through: {set_at, by}`:
  the factor in force was set with the step-up of an authenticator of the tree. Exact: the
  `password_set`/`password_changed` and `authenticator_added {type: totp}` events record the grant's
  producer and the `generation` they made (named while it equals the account's current generation
  and the factor exists); `recovery_codes_created` records the producer in the transaction that
  wrote the codes (named while codes of the current generation carry that creation time and one of
  them is unused). A completed account request replaces (self-service) or voids (admin) the
  recovery codes before it revokes the devices named lost, so their notices never name the outgoing
  set. A password or authenticator app that was marked compromised and later made active again
  (with `kaiku-admin factor reset` or by a completed account request) is no longer named, even when
  it was set through the removed phone or passkey;
- `maybe_identities_linked_through: [{id, provider, by}]`: still-linked OIDC identities that may have
  been linked through the tree: the identity of a provider linked within 20 minutes (twice the
  10-minute OIDC flow state lifetime, which starts after the step-up commits and is followed by the
  provider exchange and the one-time link code) after an `identity.link` step-up for that provider produced by an
  authenticator of the tree. The step-up records the provider (an account has at most one
  identity per provider), but the link records neither the step-up nor an event, so the
  connection is inferred from the time; every such step-up counts (`by` names the newest of them).

`by: {type, id, label}` on the contact, the factors and each identity is the authenticator of the
tree whose step-up set it: the removed one itself, an earlier key it replaced, or one added
through them. `kaiku-admin devices remove` prints "(through <kind> '<label>' <id>)" behind such a
line when `by` is not the removed authenticator, and behind an `added_through` entry with
`through`.

When one action revokes several key devices (a completed request naming several lost phones),
all of them are marked revoked before any notice is computed: no notice lists another device the
same action removes as still active, and a remaining authenticator is named once in each notice
whose tree it belongs to. Such a device can still be named as the way a remaining one came in
(`through`) or as what the removed one was itself added through (`removed_was_added_through`).

Where it can be read: the event's `details` in `GET /api/me/security-events` and
`GET /api/admin/security-events`, and the output of `kaiku-admin devices remove` (which prints the
lists) and `kaiku-admin devices list` (each key phone's and passkey's parent, "nothing",
"unknown", or that the recorded parent is not among the account's phones and passkeys). The
released apps do not show them.

Copies show nobody more than they could see before. The removal is `high`, so the confirmed
recovery contact and every admin get a copy in their Kaiku chat, readable without admin
elevation. These copies carry none of these fields (only `type`, `by`, `ended_sessions`): without
elevation an admin sees a member's active authenticators and recovery contact
(`GET /api/admin/users/{id}/details`), but not where they came from, which step-up set a factor or
the contact, or when. The elevated admin log (`GET /api/admin/security-events`) of another member
keeps the fields except `maybe_identities_linked_through` (that log already shows the factor
changes and step-ups with their authenticator; no admin route shows a member's linked identities).
The owner's own copy and log keep all.

Nothing named is revoked, ended or changed (decided: naming only). Example:

```json
{"type": "key_device", "by": "self", "ended_sessions": 2,
 "added_through": [{"type": "key_device", "id": "0d3c…", "label": "Pixel 9",
                    "created_at": "2026-11-22T14:02:11Z"},
                   {"type": "passkey", "id": "7e21…", "label": "Laptop",
                    "created_at": "2026-11-22T14:05:40Z"}],
 "maybe_added_through": [{"type": "passkey", "id": "5a10…", "label": "Old laptop",
                          "created_at": "2026-09-30T18:20:00Z"}],
 "password_set_through": {"set_at": "2026-11-22T14:07:03Z",
                          "by": {"type": "key_device", "id": "0d3c…"}}}
```

Released clients (1.0 release candidates) read only `auth_methods` from `details` and ignore every
other field; they show the plain removal notice.

**The system account "Kaiku":** fixed id `6b61696b-7500-4000-8000-000000000001`, user name `kaiku`
(reserved), refused on every auth path with that path's unknown-user answer, hidden from user lists,
search, presence, mentions, friend and bot paths. Clients recognise it only by `is_system: true`.

**Delivery** (`security_events/notices.rs`): events go through an outbox and are delivered right
after commit, else by the minute sweep (500 per run, half from the oldest end and half from a
rotating cursor, so a failing event cannot starve the rest). Each notice is a message with
`message_type: "security"` and `security_notice` in the recipient's read-only Kaiku DM (writes there
answer 403 `CHANNEL_READ_ONLY`). Recipients: the subject; for `high`, also the confirmed recovery
contact and every admin other than the subject, each as their own notice. Coalescing: per
recipient, subject and event type, events within 600 s of a notice's first event update that notice
(count, up to 50 events, `events_truncated`). Push `t=security` (FCM data or UnifiedPush JSON),
always high priority, collapse key `security-<notice_id>`, TTL 86400 s, at most one per notice per
60 s, to every push subscription the recipient has at that moment (lapsed key devices; devices named
lost while the request is open; and a device just removed by its owner, an admin, `kaiku-admin` or
because its key became invalid, whose subscription is deleted only after the notice's delivery —
without a push of its own when the notice was pushed less than 60 s earlier, and possibly without
one while the minute sweep is delivering it; a device removed by a completed account request or by
"That wasn't me" has lost its subscription by then). An update within the 60 s is not pushed at once: it sets
`push_due_at` to the last push plus 60 s, and the minute sweep, which runs once a minute, sends one
follow-up push with the count at that moment and the same collapse key once that time has passed
(row lock with `SKIP LOCKED`, so concurrent sweeps send it once; after downtime each due notice gets
one). The minute sweep never waits for a push service on any of its steps: the pushes of events it
delivers from the outbox and its follow-ups are recorded and committed first and then handed to a
background task, so no later step waits for a push service. One run
claims at most 100 follow-ups, and only when the previous follow-up batch has finished sending
(otherwise they stay due for a later run). A sweep run can have two background senders in flight:
one for the pushes of the events it delivered from the outbox, and the follow-up sender (one per
process). Each sends for at most 8 recipients at a time, each recipient's pushes one after another
for at most 30 s; an outbox sender of an earlier run that is still sending keeps its own 8. So a
recipient whose push addresses never answer delays only its own pushes, unless many such
recipients fill all slots of a sender: then a follow-up batch (at most 100 notices) can take up to
13 rounds of 30 s and other accounts' follow-ups (never an immediate push) wait for a later run,
and an outbox batch can take up to one round of 30 s per 8 of its recipients.
When more than 100 follow-ups fall due within a minute (a large server, or
after downtime), they queue up, oldest first, and are worked off at most 100 a minute; immediate
pushes and the notice in the Kaiku DM are not affected. The order is deliberate: first record the
push as sent, then send it, so the server sends each push once. A stop loses every push not yet
sent: those of the sweep runs still sending (up to 100 follow-ups and the pushes of up to 500 outbox
events per run) and those of deliveries still running. The 30 s limit per recipient applies only to
the sweep's outbox and follow-up pushes; every other delivery (the one a request starts, for its own
events or for left-over ones, and the events the sweep's account-request and reminder steps record)
sends each push right after its event, without that limit. A recipient's subscriptions are sent to
at the same time; a send ends when the slowest address answers or times out (each request to a
provider times out after 10 s). In the sweep's senders a recipient's pushes go one after another
within the 30 s, so an address that never answers still slows each of them, and those that have not
started by then are not sent. A push recorded as sent that then fails, times out, is cut off by the limit or
by a server stop is not sent again; this holds for the immediate push too. A refused or timed-out push leaves a WARN line with the notice id and the
provider kind (never the address or the content). Only a push that failed has a line of its own; a
push that went out has none. When the 30 s limit cuts a recipient off, one WARN line names the
recipient and every notice of its pushes in that batch, those already sent included, without a
provider kind. A stop logs nothing about pushes not yet sent.
The notice in the Kaiku DM stays correct. "Push now", "due" and
"dealt with" are decided on the database clock at the moment of the statement; an event's
`delivered_at` is the moment it joined its notices. The time of the owner's report is the start of
the report's transaction. An event whose `delivered_at` (stamped inside its delivery, just before
that commits) is later than that time still gets its follow-up; an event stamped earlier does not,
even if its delivery commits a moment after the report began. No follow-up when the owner reported one of the
notice's events ("That wasn't me") after its newest event joined (also for the admin and
recovery-contact copies); the read position in the Kaiku DM
does not count, since any session of the account can move it. IP and place only in the owner's own copy and the admin log.

**Actions** are computed per reader on every read: `repudiate` (`via: step_up|part2`, with the
warning), `cancel_request`, `remove_device`, `confirm_contact`. `repudiate` is listed only on the
reader's own event. `step_up` is decided for the account: it is listed when some phone or passkey of
the account that is older than the event could carry the report out now. `part2` is listed when the
account has no active phone or passkey and the reading session is older than the event. The reading
session may still be refused: a report confirmed with the event's own phone or passkey, a chat-only
(probation) session, or a report with a code when the account has no usable authenticator app and no
recovery code left.

**Recovery contact:** `PUT /api/me/recovery-contact {user_id}` (full + `recovery_contact.set`),
`DELETE` to remove; admin `PUT /api/admin/users/{user_id}/recovery-contact` (non-admin targets).
Never an admin, the account itself or the system account (`RECOVERY_CONTACT_INVALID`). The contact
confirms with `POST /api/me/recovery-contact-for/{user_id}/confirm` (full, no step-up); a contact
who became admin cannot confirm. `counts_from = confirmed_at + ACCOUNT_REQUEST_DELAY_HOURS`.

## 12. Concurrency: the B.7 rules and lock order

1. **One transaction per transition, serialised per account.** A transition locks, in **one
   statement and ascending id order**, the `users` rows of every account it changes or takes
   authority from (`transition::lock_accounts`, `FOR NO KEY UPDATE`): the subject, the acting admin
   or contact, and the accounts whose open requests record an affected canceller
   (`lock_scope`/`lock_route_change`/`lock_for_start`: read the set, lock, re-check, retry from a
   savepoint if it changed, at most 3 times, then 503). Under the locks it re-checks every
   precondition, consumes its challenge or grant, applies the effect and writes the audit row.
2. **Invalidation cascades** (`approvals/cascade.rs`), in the transaction of their cause: ending a
   session voids its grants, desktop flows and enrolments; revoking an authenticator ends its
   sessions and voids its open challenges, grants, enrolments and `admin` requests (a key device
   also ends the sessions it confirmed, and, if it had ever been active, those whose confirming
   device is unknown); demoting an
   admin voids the `admin` requests they started; a new factor generation ends the sessions that
   signed in with the old one (`factor_ended`), then attempts (`expired`) and requests (`void`)
   that used it; unlinking a sign-in provider does the same for what used one (section 7.4); a
   request with no route left is `void`; ending a
   request voids its child enrolment and pending authenticator.
3. **Timers** run in a sweep every minute under rule 1.
4. **Consumption re-checks authorisation:** collect only while the approving device is active and
   the generation unchanged; grants only while session and authenticator are; enrolments only while
   the issuer is valid; requests only while a route remains.

**Lock order:** accounts (one statement) → device rows → session rows → challenges and enrolments →
login attempts. Device-side transitions (claim, answer, deny, release) lock accounts → device →
session → challenge → attempt; the PC side (collect, TOTP step) locks the attempt's account →
attempt; poll, cancel and the sweep touch only attempt rows. `kaiku-admin sessions end` and the
session end of an account deletion take the account lock before their sessions, and so does every
logout. Refresh does not take the account lock and touches only its session's row, that session's
grants and enrolments. A PC's enrolment confirmation locks the enrolment row before it locks its own
session row. The end of that same session for a reused refresh token in the same moment can
therefore wait in a cycle with it; the database then ends one of the two requests with an error
(500) and the other completes. A logout cannot: it and the confirmation take the account lock
first. The cascades of a revoked
key device and of an ended factor generation run under the account lock of their cause and lock, in
this order, session rows (ended), grants and enrolments, then challenges, attempts and requests; a
collect that holds the same account lock (account → attempt → new session) can therefore neither
interleave with them nor wait on them in a cycle. `FOR NO KEY UPDATE` still conflicts with itself,
so transitions serialise, but it does not block the `FOR KEY SHARE` of foreign-key inserts (notices,
events, sessions), which removed a class of deadlocks. Every deadlock that was fixed had been
reproduced (`40P01`) and is pinned by a test (implementation notes); the cycle of an enrolment
confirmation with the end of its own session for a reused refresh token, described above, is not
fixed and not pinned by a test.

## 13. Per-account counters

`ratelimit/account.rs` keeps Valkey hashes `ratelimit:acct:password:{sha256(lower(trim(username)))}`
and `ratelimit:acct:totp:{user_id}:{generation}`.

- One Lua script updates count, epoch, the next allowed time and the expiry atomically.
- **Reserve before check.** Every password and TOTP check (`/auth/login`, the attempt's TOTP step,
  the bootstrap and recovery request factors, owner-rule part 2) first calls `reserve`: the same
  script, gated on `next` — while the delay runs it answers 429 and counts nothing (the bootstrap
  request answers a waiting code neutrally, 401 without `Retry-After`), else it counts
  the try as a failure at once. Then the check runs and the try is settled: a success resets the
  counter (`reset_epoch`), a failure applies the effects below with the reserved count, and a try
  whose check failed with a server error (the user lookup, the stored secret or the record of used
  codes) is given back (`give_back`: its throttle claim is always released; the count goes back
  only while epoch and count are unchanged, else the try stays counted; a delay it started stays
  unless the count falls below 5). Such a try never resets the counter. Other server errors after
  the reservation leave the try counted: a database error in `password_next_step`, an unreadable
  stored password hash (verified as wrong). Server errors answer 503 when Valkey fails and 500 for
  a database or other internal error. A success whose `reset_epoch` fails still answers as a
  success; the try stays counted and a `warn` log names the factor and the account id. Parallel tries therefore
  get distinct counts, and a burst checks at most 5 before the delay. The TOTP sign-in step
  reserves under the account lock, after the attempt checks, so no early refusal needs a give-back. The bootstrap password is
  reserved before the request's transaction (a refusal answers before anything is written); the
  bootstrap code and both recovery factors are reserved inside it, so a refused try counts no start
  and consumes no recovery code.
- **When a try resets.** A password try resets exactly when `login::password_next_step` returns a
  step (password right, factor `active`, a usable second step, the hash unchanged) — the same
  decision on `/auth/login`, the bootstrap password and the recovery password; every other password
  try settles as a failure. On the bootstrap request this decision stands on its own: a right
  password with a step resets the password counter also when the request is then refused. A banned
  account is no exception (`password_next_step` does not look at bans): `/auth/login` resets and
  answers 403 `ACCOUNT_BANNED`, the bootstrap request resets and answers neutrally. A TOTP
  code resets when it is right, on the bootstrap request only when the request goes on past the
  code (`bootstrap_open`, and an active password when the first factor is the password): settled
  before `insert_tx`, so also when the request is then refused with 409 `ACCOUNT_REQUEST_OPEN` /
  `NO_INDEPENDENT_CANCELLER`. `check` and `count_failure` remain: `check` gives the early answer before a bootstrap OIDC code is spent
  (a running delay → the neutral 401; a Valkey error → 503, a database error → 500; the one-time
  code is not spent), and both serve the tests.
- **Known property.** On the TOTP sign-in step and on the account-request routes, store calls run
  inside the transaction under the account lock: those of the bootstrap code and of both recovery
  factors, and the redemption of a one-time sign-on on the recovery request. (The bootstrap request
  checks the code's delay, redeems its one-time sign-on and reserves its password before its
  transaction.)
  If Valkey hangs, each such call can hold its database connection for up to the Valkey command
  timeout (`VALKEY_COMMAND_TIMEOUT_MS`, 3 s by default), and one request can make several of them
  under the lock (the reservation, the record of used codes, a give-back, and on the account
  requests the reset); a reservation that times out answers 503, a success reset that times out
  is logged and the answer stands.
- From the 5th consecutive failure the next try waits `30 s · 2^(n−5)`, at most 3600 s (from the
  12th failure on); 429 `TOO_MANY_ATTEMPTS` + `Retry-After`.
- Every 20th failure records `guessing` (coalesced).
- At 100 the factor becomes `throttled`: the script's `HSETNX` claim (`p:{epoch}:{claimed_at}`) lets
  exactly one failure at or past 100 per epoch apply the effects; the claimant settles or releases
  it by compare-and-set; a claim older than 300 s is taken over. 100 TOTP failures after a correct
  password (sign-in attempt or bootstrap) also mark that password generation `compromised`.
- A success starts a new epoch (`reset_epoch`); effects (password and TOTP alike) re-read the
  counter under the account lock and apply only while epoch and count (and for TOTP the
  generation) still match. **Decision:** effects that already read (≥ 100, epoch E)
  apply even if a success commits concurrently: crossing 100 wrong codes is decisive on its own,
  and the concurrent success may be the attacker's lucky guess.
- The TOTP counter is keyed by generation, so a renewal starts fresh and failures against the old
  secret never throttle the new one.
- Counters expire after 24 h without failures. Valkey down → 503.
- The CLI resets (`throttle reset`, `factor reset`) call `reset_epoch` on their counters inside
  their transaction, under the account lock and before the commit, so effects of an earlier
  failure that wait for that lock see the new epoch and do not apply. If Valkey does not answer a
  read, the command stops before it changes anything. If Valkey does not answer a reset, the
  command stops before its commit and says so; a counter it had already reset stays reset, and a
  reset whose answer did not arrive may still have taken effect. If the database does not confirm
  the commit after the counter reset, the counter stays reset. In each case the message says so,
  and running the command again completes the change; the account gets no notice for a wait time
  that the failed run had already cleared. `throttle reset` makes up to four calls to Valkey while
  it holds the account lock (it reads both counters, then resets both), `factor reset` one; a Valkey
  that hangs holds that lock for up to the command timeout per call. A failed command exits with 1.

## 14. What is deliberately not a security signal

- **IP addresses, networks and places** decide nothing. Being on the same Wi-Fi or home network
  gives no extra trust, no shorter wait and no in-person exception: a shared network is an inference
  that carrier-grade NAT, VPN exits and misconfigured proxies defeat. IPs are stored for display,
  audit and the per-IP request limits only (taken from forwarding headers only behind
  `RATE_LIMIT_TRUSTED_PROXIES`).
- **No GeoIP.** v1.0 removed the external GeoIP calls at login and refresh; `place` is always empty.
- **Device labels** ("a device calling itself …") are self-reported and shown as such.
- **The passkey signature counter** is a signal only: a regression is audited
  (`auth.passkey.counter_regression`) and the assertion is still accepted; the stored counter keeps
  its high-water mark. (webauthn-rs 0.5.5 would refuse; Kaiku verifies against a working copy with
  counter 0.)
- **The BS (backup state) flag** is stored as risk information only; BE must match.
- **Unverified attestation chains** are stored for a later verifier; only the leaf's reported
  properties are checked.
- **OIDC `amr`/`acr`** values are not mapped to full assurance.
- **Time alone** never authorises anything: a request completes because of its factors, the wait
  and the absence of a cancel.

## 15. Known residual risks and coordinator decisions

Residual risks (spec B.6, as implemented):

1. **Real-time relay of QR and password confirmation.** A phishing page can proxy the real QR code;
   the victim's scan yields a *probation* session for the attacker, which reads and writes chats
   until noticed and ended. It never becomes full. Mitigated by context screens, "I didn't start
   this", notices with "That wasn't me", origin pinning, `may_approve` off for family accounts.
2. **Forwarded desktop ceremony.** Gains nothing unless the victim copies the code out of the
   browser's developer tools; the page warns against forwarded links.
3. **Dictation in the enrolment direction.** A scammer who sees a victim's setup QR (screen sharing)
   can claim it and dictate their phone's code. Limited by the self-reported label, the warning
   text, `may_approve` off (no "Add a phone") and "That wasn't me", which revokes only the new device.
4. **A social-engineered admin.** Limited by the recorded claimant check, the wait for every existing
   account and recorded cancellers that do not run through that admin. A *new* account set up
   remotely has no wait. Where the admin is also the operator, the CLI is an audited, notified
   same-day bypass.
5. **The admin's phone is the root of trust** for admin setups; a malicious admin is not contained,
   but cannot act at once on other admins' accounts.
6. **Stolen request factors** start a request that completes unless cancelled; a cancel marks the
   used generations compromised. The owner's own "That wasn't me" can void their own request (the
   apps warn first); during a bootstrap only an admin can help afterwards.
7. **A stolen phone plus its screen lock** is the key until removed; remove it first ("Remove device
   now"). Removing it also ends at once every sign-in it confirmed (QR, password or OIDC + phone).
   What it added while it was in the thief's hands (another phone, a passkey) stays until removed or
   reported with "That wasn't me": the removal's notice names it (`details.added_through`), and the
   owner or admin must remove it by hand. Nothing is revoked with its parent, so an honest new phone
   set up with the old one survives the old one's retirement. For authenticators from before the
   parent was recorded the notice can only say "may have been added through it". A phone or
   passkey added through another one stays active when that one is removed, whoever removes it;
   each addition and each removal records its own notice. What the thief set with the phone
   (password, authenticator app, recovery codes, an account request) stays too: a password and
   authenticator app he set still sign in (chat only) after the phone is removed. The removal names
   them where it can (section 11), but the owner must renew them and cancel a request he did not
   start. Until the apps show the names, they are in the owner's security events
   (`GET /api/me/security-events`), the elevated admin log and `kaiku-admin devices remove`. When
   the operator changes the passkey domain (RP ID), every passkey is revoked without a notice, so
   nothing names what was added through them either.
8. **Full access on a PC needs a passkey;** Linux + Firefox means a FIDO2 security key or Chromium.
9. **Lockout abuse** of phone-less users without a passkey (section 13).
10. **Refresh retry window:** a refresh token used within 120 s of its rotation yields the same
    successor. Two holders who always refresh within 120 s of each other are recognised after 5
    generations (about 75 minutes), everyone else as soon as one presents an older token.
11. **All notification addresses live on this server;** a server that is down notifies nobody (and
    completes nothing).
12. **Documented deviations:** session lifetimes beyond NIST §2.2.3's 24 h / 1 h (a stolen session is
    usable for weeks while used weekly); the 10 s window on PIN-only API 26–29 phones; attestation
    not verified against Google's roots (the server cannot itself confirm per-use UV or hardware
    backing); refresh tokens are bearer tokens (not sender-constrained).
13. **Owner-rule part 2 cannot tell who reports.** On an account without a strong authenticator a
    report is confirmed with a TOTP code or a recovery code, and the server cannot tell the owner
    from someone else who knows them. What the owner keeps and loses: a report confirmed with a
    recovery code does not end the sign-in it is made from for a blocked password or authenticator
    app; one confirmed with an authenticator code ends that sign-in too if it used the blocked
    password or authenticator app, like every other sign-in that used it. Sign-ins that used
    neither (for example through the identity provider) stay. The owner gets back in with a phone
    or passkey, through a recovery with a recovery code, or with the admin's help.
14. **Request-notice fatigue:** at most 3 self-service starts per account per delay period.
15. **The waiting time for new authenticators has limits** (section 9). It stops a *newly added*
    phone or passkey from removing or having revoked an older one and from replacing the password,
    TOTP or recovery codes. Such a newcomer can still disturb the account without taking it over: mark
    the password or TOTP compromised through "That wasn't me" or "I didn't start this" (the owner sets a
    new one from an older device), end sessions, cancel an account request, add a further phone,
    schedule the account's deletion, which the owner can undo for 30 days, change or remove the
    recovery contact, and link a sign-in provider identity. The last two outlast the newcomer's
    removal (a new contact counts as a canceller only one delay after confirming; a linked identity
    gives at most a chat-only first factor), so after removing an unknown device the owner checks the
    recovery contact and the linked sign-in methods. Two more things stay as they are: a set-up that
    the owner confirms can replace the key of another phone of the account (after confirming a set-up,
    check the phone list; the confirming phone can remove the new device at once), and
    on *other* members' accounts an admin's actions are not held back by this rule, also when the
    admin's own phone or passkey is new. An **old device in the wrong
    hands is not limited** by this rule: a stolen phone that has been a key for longer than the delay
    can still do all of the above until it is removed (risk 7). A phone set up again on the same
    install is new again, so an honest owner who re-installs the app waits one delay before acting
    against an older device from it.
16. **Setup links through the custom scheme on Android.** A setup link for a server whose host is
    not built into the app as a verified App Link (every self-hosted server, and the official one
    while Android has not verified it yet) opens the `/setup` page, whose "Open in Kaiku" button
    hands the code over as `kaiku://setup`. The button names the Kaiku app's package, so the browser
    gives the code only to Kaiku. Another installed app can still register `kaiku://` and receive
    links opened some other way. Limited by the person's confirmation of the server and the account
    on the phone, the six-digit code the issuer must type in, and the setup code's short lifetime.

Coordinator and maintainer decisions recorded in the implementation notes:

- **Signature counter is only a signal** (spec B.1 over the LP plan's DC4), as in section 14.
- **100 failures are decisive** (Codex r4 #1), section 13.
- **`ACCOUNT_BANNED` after a correct password** with a second step is kept: a banned person is told
  so; wrong guesses still count. A wrong password still gets the neutral answer.
- **Two sign-ins racing in one browser without Web Locks (accepted for v1.0, LP review round 2).**
  With Web Locks they finish one after the other. Without them: if an older
  passkey sign-in's `/auth/passkeys/login/finish` answer arrives after a newer sign-in in the same
  browser has completed, its `Set-Cookie` overwrites the newer sign-in's refresh cookie. The client
  then ends the stale session (`endStaleSession`), so the newer session can no longer refresh and
  must sign in again when its access token expires, after at most 15 minutes. The stale session
  never stays live and no other account is adopted. Fable, Codex and Argon accepted this
  availability limit for v1.0.
- **Refresh across tabs.** All tabs share one HttpOnly refresh cookie, and the client serialises
  refreshes with a Web Lock. In a browser without Web Locks, or when a lost refresh
  response is asked for again only after more than 120 s (a laptop put to sleep in that moment),
  presenting the spent token again counts as reuse and ends the session (`SESSION_REUSED`). The
  user signs in again. A longer retry window would weaken reuse detection.
- **`kaiku` rename:** a pre-existing account named `kaiku` is renamed by the migration rather than
  failing the upgrade.
- **Rate-limit code:** the v1.0 categories (`ApprovalLogin`, `AuthFlow`, `AuthRequestStart`,
  `AuthPasskey`) answer 429
  `TOO_MANY_ATTEMPTS` with `Retry-After`; older categories keep `RATE_LIMITED`.
- **Desktop passkey `sign_in` takes an optional `username`** (C29 amendment), so a shared PC does
  not sign in another account's passkey by mistake.
- **Form POST hand-off ships**, no `fetch()` fallback (LP spike B).
- **`webauthn-rs` pinned exactly** (`=0.6.3`); stored passkeys from 0.5.5 stay readable.
- **`OFFICIAL_RELEASE_CERT_SHA256`** is the release certificate `A0:B9:…:C3:5B`; store-signed builds set `PASSKEY_ANDROID_CERT_SHA256`.
- **Banned accounts and admin requests:** a due admin request of a banned account waits and completes
  at the first tick after the ban ends.

Known gaps between spec and clients (rc.3):

- The server supports the Android app's own key as a request's staged authenticator, but the Android
  app opens recovery and "Secure my account" as web pages; there the new phone is staged by scanning
  a setup QR.
- The recovery-contact picker lists only people on the web friends list (Android: people with a DM),
  since the server has no general user search.
- **Code note** on the spec's "notice at 20 failures": the code records `guessing` at every 20th
  failure (coalesced), not only at the 20th.

## 16. Timers and constants

| Value | Default | Where |
|---|---|---|
| Access JWT | 900 s | `JWT_ACCESS_EXPIRY` |
| Refresh inactivity | 7 d | `JWT_REFRESH_EXPIRY` |
| Absolute cap | web 30 d, desktop/Android 90 d | `auth/client_class.rs` |
| Refresh retry window | 120 s | `auth/refresh.rs` |
| Live sessions per account | 50 (1–1000) | `MAX_SESSIONS_PER_USER` |
| Session re-check on sockets | ≤ 60 s | `config.rs` |
| Denylist TTL | access lifetime + 60 s | `auth/revocation.rs` |
| Login attempt / QR token / claim / collect | 600 s / 60 s / 120 s / 60 s | `auth/login_attempts/core.rs` |
| Long-poll wait / concurrent long-polls | ≤ 25 s / 32 | same |
| Challenge maximum | 10 min | `approvals/core.rs` |
| `device_login`, `device_stepup` challenge | 120 s | `approvals/device_login.rs`, `approvals/handlers.rs` |
| Step-up grant | 300 s | `auth/step_up.rs` |
| Elevation | 15 min | `admin/system.rs` |
| Setup token / code / tries / open per issuer | 10 min / 5 min / 3 / 5 | `approvals/enrollments/mod.rs` |
| Passkey ceremony / desktop flow / pending result | 300 s / 600 s / 60 s | `auth/passkeys/` |
| Active passkeys per account | 10 | `auth/passkeys/mod.rs` |
| OIDC state / hand-off and link code / request-factor freshness | 600 s / 60 s / 300 s | `auth/login.rs`, `auth/oidc.rs`, `auth/account_requests/recovery.rs` |
| Registration ticket | 30 min | `auth/registration.rs` |
| Account request delay | 24 h (24–72) | `ACCOUNT_REQUEST_DELAY_HOURS` |
| Finish window / ready-soon notice | 24 h / 1 h before | `auth/account_requests/core.rs` |
| Self-service starts | 3 per delay period | `auth/account_requests/recovery.rs` |
| Recovery codes | 10 × 13 base32 characters | `auth/recovery_codes.rs` |
| Password length | 8–128 | `auth/password_policy.rs` |
| Per-account delay / notice / throttle / claim takeover / counter TTL | from 5th: 30 s doubling to 3600 s / every 20 / 100 / 300 s / 24 h | `ratelimit/account.rs` |
| Notice coalescing / push interval / events per notice / sweep batch | 600 s / 60 s / 50 / 500 | `security_events/notices.rs` |
| Bootstrap reminder | 30 d | `auth/security_overview.rs` |
| Security log page | 50 (≤ 100) | `security_events/handlers.rs` |
| Timer sweep | 1 min | `auth/timers.rs` |
| Cleanup of ended sessions, finished challenges and enrolments | 30 d | `db` cleanup jobs |

## 17. Error-code reference

All errors use the body `{"error": CODE, "message": string}`; listed extra fields sit next to
`error`. Clients show their own text per code.

**Sessions and guards**

| Code | Status | Meaning |
|---|---|---|
| `INVALID_TOKEN` | 401 | Token without `sid`, unknown, ended or another user's session; also an unrecognised refresh token |
| `SESSION_REUSED` | 401 | A spent refresh token was presented again; the session ended |
| `SESSION_EXPIRED` | 401 | Inactivity (7 d) or the absolute cap |
| `ACCOUNT_BANNED` | 403 | The account is banned |
| `FULL_SESSION_REQUIRED` | 403 | The action needs a full session |
| `STEP_UP_REQUIRED` | 403 | No valid grant for this action and target |
| `AUTHENTICATOR_TOO_NEW` | 403 | `{allowed_at}`: the phone or passkey that confirmed was added less than the request delay ago and the action would act against an older one (section 9); the grant stays unused |
| `NOT_ADMIN` | 403 | Not a system admin (also for `admin.*` step-ups) |
| `ELEVATION_REQUIRED` | 403 | Admin mode is not open |
| `SERVICE_UNAVAILABLE` | 503 | Valkey or the database is unavailable where it is required |

**Sign-in**

| Code | Status | Meaning |
|---|---|---|
| `INVALID_CREDENTIALS` | 401 | The neutral answer (sign-in, request starts) |
| `INVALID_MFA` | 401 | Wrong or replayed TOTP code (counts) |
| `TOTP_UNAVAILABLE` | 403 | No TOTP, TOTP throttled or compromised, or a TOTP step on a QR attempt |
| `AUTH_METHOD_DISABLED` | 403 | Password sign-in while local accounts are switched off, or a provider flow while provider sign-in is |
| `TOO_MANY_ATTEMPTS` | 429 | Per-account delay or a v1.0 request limit; `Retry-After` |
| `CLIENT_OUTDATED` | 400 | A pre-v1.0 request shape (e.g. `mfa_code`, missing `client_challenge`, no desktop header) |
| `OIDC_CLIENT_OUTDATED` | 400 | An old desktop OIDC start |
| `OIDC_HANDOFF_INVALID` | 400 | OIDC one-time code unknown, used, expired or wrong verifier, or its link no longer signs in |
| `OIDC_LINK_INVALID` | 400 | Link code unknown, used, expired or of another session |
| `IDENTITY_ALREADY_LINKED` | 409 | The identity belongs to another account, or the account already has one of this provider |
| `OIDC_ACCOUNT_NOT_FOUND` | hand-back | The provider identity is linked to no account |
| `LOGIN_ATTEMPT_UNKNOWN` | 404 | Unknown attempt or wrong collection secret |
| `LOGIN_ATTEMPT_NOT_READY` | 409 | Collect before approval |
| `LOGIN_ATTEMPT_ENDED` | 410 | `{state}`: the attempt ended |
| `LOGIN_CODE_STALE` | 404 | The scanned token matches nothing |
| `LOGIN_ATTEMPT_CLAIMED` | 409 | Another device holds the claim |
| `LOGIN_ATTEMPT_OTHER_ACCOUNT` | 409 | A password/OIDC attempt of another account |
| `REGISTRATION_TICKET_INVALID` | 404 | Unknown or expired registration ticket |
| `PASSWORD_REJECTED` | 400 | `{reason: length|breached|context}` |

**Approvals and key devices**

| Code | Status | Meaning |
|---|---|---|
| `APPROVAL_NOT_FOUND` | 404 | Unknown challenge, or another device's |
| `APPROVAL_STATE` | 409 | The challenge is not open (or its attempt moved on) |
| `APPROVAL_EXPIRED` | 410 | The challenge expired |
| `SIGNATURE_INVALID` | 400 | The signature does not verify |
| `APPROVAL_RESPONSE_MISMATCH` | 400 | The transferred token does not match |
| `APPROVAL_NOT_ALLOWED` | 403 | `may_approve` off, or a demoted issuer |
| `KEY_DEVICE_REQUIRED` | 403 | Needs the session of an active key device |
| `KEY_DEVICE_UNKNOWN` | 404 | No such key device |
| `KEY_DEVICE_PENDING` | 409 | `{ready_at}`: waits for its request |
| `KEY_DEVICE_REVOKED` | 403 | The key device was revoked |
| `LAST_STRONG_AUTHENTICATOR` | 409 | Would remove the owner's last strong authenticator |

**Enrolment**

| Code | Status | Meaning |
|---|---|---|
| `ENROLLMENT_TOKEN_INVALID` | 404 | Unknown, cancelled or expired setup token; unknown id or wrong claim secret at status |
| `ENROLLMENT_ALREADY_CLAIMED` | 409 | Claimed or done already |
| `ENROLL_CODE_WRONG` | 400 | `{tries_left}` |
| `ENROLLMENT_FAILED` | 410 | Third wrong code |
| `ENROLLMENT_STATE` | 409 | Code expired, or the enrolment or its PC issuer is no longer valid |
| `ENROLLMENT_LIMIT` | 409 | 5 open setup codes per issuer |
| `ENROLLMENT_DEVICE_IN_USE` | 400 | The install is a live key of the account (pending claim) or the issuer's own |
| `ENROLLMENT_TARGET_SELF` | 400 | Admin setup for the admin's own account |
| `DEVICE_UNSUITABLE` | 400 | `{reason: attestation_missing|attestation_properties}` |

**Account requests, owner actions, contacts**

| Code | Status | Meaning |
|---|---|---|
| `ACCOUNT_REQUEST_OPEN` | 409 | One open request per account |
| `NO_INDEPENDENT_CANCELLER` | 409 | No route by which someone else could cancel |
| `REQUEST_FACTOR_INVALID` | 401 | `{recovery_codes_left}`: code consumed, second factor wrong |
| `ACCOUNT_REQUEST_NOT_READY` | 409 | `{state}`: not `ready` (or expired, void, completed) |
| `ACCOUNT_REQUEST_COMPLETED` | 409 | Cancel lost against completion |
| `CANCEL_NOT_ALLOWED` | 403 | Not a canceller of this request |
| `REPUDIATE_NOT_ALLOWED` | 403 | Not repudiable by this reader |
| `EVENT_ALREADY_REPUDIATED` | 409 | Already reported |
| `RECOVERY_CONTACT_INVALID` | 400 | An admin, the account itself, the system account or unknown |
| `ADMIN_TARGET_IS_ADMIN` | 403 | Immediate action on another admin's account |
| `CHANNEL_READ_ONLY` | 403 | Write to the Kaiku DM |

**Passkeys**

| Code | Status | Meaning |
|---|---|---|
| `PASSKEYS_UNAVAILABLE` | 503 | Passkeys not configured |
| `PASSKEY_CEREMONY_INVALID` | 400 | Ceremony expired (300 s) or used |
| `PASSKEY_INVALID` | 400 | Origin, RP ID, UV, BE or signature check failed |
| `PASSKEY_UNKNOWN` | 400 | Not (or no longer) registered; clients signal it unknown |
| `PASSKEY_PENDING` | 409 | `{ready_at}`: waits for its request; never signalled unknown |
| `PASSKEY_USER_MISMATCH` | 400 | Another account's passkey |
| `PASSKEY_NOT_DISCOVERABLE` | 400 | The authenticator made no resident credential |
| `PASSKEY_ALREADY_REGISTERED` | 409 | Already registered |
| `PASSKEY_LIMIT` | 409 | 10 active passkeys |
| `PASSKEY_HANDOFF_INVALID` | 400 | Desktop redemption failed |
| `PASSKEY_CANCELLED` | – | Only as the hand-off `error` field |
