# Commands Module

**Parent:** [Tauri Source](../AGENTS.md)

**Purpose:** Tauri IPC command handlers that bridge the Solid.js frontend with Rust backend functionality. All user interactions (login, send message, join voice) flow through these commands.

## Architecture

```
Frontend (TypeScript)
    ↓ invoke('command_name', { args })
Tauri IPC (JSON serialization)
    ↓
Command Handler (Rust)
    ↓ uses AppState
Backend Services (HTTP, WebSocket, Audio, WebRTC)
    ↓ returns Result<T, String>
Frontend receives Promise<T>
```

## Module Structure

**No REST proxies.** Plain server REST calls (guilds, channels, messages, DMs,
pins, favorites, preferences, admin, pages, roles, MFA, QR login, DM call
signalling) go from the webview through `httpRequest` in
`client/src/lib/tauri/common.ts`, with the base URL and access token from
`get_auth_info`. Commands here exist only for session/auth, WebSocket, voice
and media, tray, local settings, crypto/E2EE, presence scanning, sound and
clipboard.

| File | Purpose | Key Commands |
|------|---------|--------------|
| `auth.rs` | Authentication, registration, logout | `login`, `register`, `logout`, `get_current_user` |
| `oidc_loopback.rs` | Hardened GET loopback listener + secrets | — (used by `oidc_link`; secrets by every desktop flow) |
| `oidc_link.rs` | Linking a sign-in provider: start, loopback wait, completion by the same session | `oidc_link_identity` |
| `oidc_delivery.rs` | Desktop OIDC sign-in and request factor through LP's loopback POST (C29 step 8) | — (used by `oidc_authorize`, `request_oidc_factor`) |
| `login_flow.rs` | Login attempts (C27, SM1): phone QR, password/OIDC confirmation, TOTP step | `login_attempt_create`, `login_attempt_poll`, `login_attempt_collect`, `login_attempt_totp`, `login_attempt_cancel` |
| `pre_session.rs` | Account requests and registration tickets (C27) | `account_request_start`, `request_oidc_factor`, `pre_session_request`, `pending_registration` |
| `crypto.rs` | E2EE encryption operations (Olm + Megolm) | `init_e2ee`, `encrypt_message`, `decrypt_message`, `create_megolm_session`, `encrypt_group_message`, `decrypt_group_message` |
| `voice.rs` | Voice channel join/leave, mute/deafen | `join_voice`, `leave_voice`, `set_mute`, `handle_voice_offer` |
| `settings.rs` | User preferences (audio, theme, etc.) | `get_settings`, `update_settings` |
| `websocket.rs` | WebSocket lifecycle and subscriptions | `ws_connect`, `ws_disconnect`, `ws_subscribe` |
| `mod.rs` | Module root (exports all command modules) | — |

## Sign-in and pre-session rules (v1.0, C27)

- **Never a session from a password.** `login` returns the `LoginStep` JSON
  (`confirmation_required` / `totp_required`); `mfa_code` is gone. Sessions
  start only at `login_attempt_collect`, `login_attempt_totp` (both probation)
  and LP's passkey sign-in (full, `adopt_tokens_for`), all through
  `SessionManager::adopt_tokens_checked`,
  which ends a session that was live before (best effort `POST /auth/logout`
  with the old bearer and refresh token). Its keyring entry goes while the token
  lock is held; its server is asked in the background, for 10 s at most.
- **A sign-in wins over a restore:** `abandon_restore` (the person chose to sign
  in) and every sign-in that has its tokens keep a restore still running from
  installing its session. If its server answers late, that session is ended
  there and its entry removed. A restored session that has no profile yet goes
  at once with `abandon_restore`: from memory, from the keyring and, in the
  background, at its server; a renewal under way does not bring it back.
  Known limit: a sign-in waits up to 10 s for an answer that the old server
  still owes.
- **A stored login that was never restored** (its server did not answer at the
  start) ends when another sign-in is stored: its entry goes at once, and its
  own server is asked to end the session in the background. If the keyring
  could not be read or cleared then, this is made up for before the next login
  is stored, and at a sign-out.
- **Server addresses:** `normalize_server_url` takes `https`, or `http` for
  `localhost`, `127.0.0.1` and `[::1]`, refuses a query, a fragment, user info
  and control characters, and returns one spelling (lower case, no default port,
  no trailing slash); the webview has the same rule in `lib/serverAddress.ts`.
  A path and a trailing dot of the host stay; `tauri.localhost` is refused.
  Keyring entries are named after the address, so one that is already spelled
  that way must stay as it is. One stored under another spelling (a trailing
  slash) is found under it, used in the one spelling and moved at the next
  write. A stored login for a refused address needs a new sign-in.
- **Keyring failures are said:** a renewed login that cannot be stored removes
  the old entry and emits `auth:not_remembered` once; a restore that cannot read
  the keyring answers `error_reason: "keyring_unavailable"`.
- **Attempt verifiers stay in Rust** (`session/attempts.rs`): `login` and
  `login_attempt_create` draw a verifier (`oidc_loopback::new_secret`) and send
  only `client_challenge = S256(verifier)`; poll, collect, totp and cancel send
  `{verifier}`. The verifier is dropped on a terminal state, a 404/410, collect,
  cancel and after 10 min (at most 8 kept). The webview names the attempt id.
- **`X-Kaiku-Client: desktop`** on every session-creating call (`/auth/login`,
  `/auth/login-attempts*`, `/auth/oidc/desktop/exchange`, `/auth/register`,
  `/auth/account-requests`).
- **Pre-session secrets** (`session/pre_session.rs`): `account_request_start`
  strips `request_secret` and keeps it in the keyring (`account_request:<base>`
  + `account_request_server`), deleted after `finish`, a withdraw or a terminal
  `GET …/current`. `register` keeps `registration_ticket` in memory and, with
  its expiry (30 min), in the keyring (`registration_ticket`), so a restart
  continues the registration; `pending_registration` names its server. It is
  deleted when something is bound, the server no longer knows it, its time is
  over or somebody signs in.
  `pre_session_request(kind, method, path, body)` sends only allowlisted
  method + path pairs (no query) with `X-Kaiku-Request-Secret` /
  `X-Kaiku-Ticket`; anything else is `PATH_NOT_ALLOWED` without a request.
- **Errors are bare server codes** (`SessionError::Server` displays the code;
  `CODE:<secs>` with a `Retry-After`, `CODE:<secs?>:{json}` with the extra error
  fields such as `tries_left`; `session_request` too). The webview maps them with
  `nativeAuthError` + `errorText`.
- **Refresh end reasons:** 401 `SESSION_REUSED` → `SessionEvent::Expired(Reused)`,
  any other 401/403 → `Expired(Expired)`; the `auth:session_expired` event
  carries `{reason}`.
- **OIDC delivery** (C29 step 8, `oidc_delivery.rs`): `oidc_authorize` and
  `request_oidc_factor` bind LP's `loopback_post` listener first, start with
  `loopback_port` + `callback_path` + `client_challenge` (no `redirect_uri`;
  the start answers `{url, flow_id}`), open only an `https` provider URL with
  `open_browser_with(app, url, settings.passkey_browser)` and wait at most
  5 min for the hand-off POST. Sign-in redeems the code at
  `/auth/oidc/desktop/exchange` (→ `LoginStep`, verifier kept under the
  attempt id); the request factor returns `{oidc_code}` and keeps the
  verifier for `account_request_start`. Errors: the server's bare code,
  `OIDC_TIMEOUT`, `PASSKEY_BROWSER_FAILED`, `OIDC_FAILED`. Only
  `oidc_link_identity` still uses the GET hand-back of `oidc_loopback`.

## Key Patterns

### Command Signature
All commands follow this pattern:

```rust
#[command]
pub async fn command_name(
    state: State<'_, AppState>,        // Injected by Tauri
    app: AppHandle,                     // Optional: for emitting events
    param1: String,                     // User input (JSON deserialized)
    param2: SomeStruct,                 // Serde-deserializable types
) -> Result<ReturnType, String> {      // Result for error handling
    // Implementation
}
```

**Rules:**
- Always `pub async fn`
- Return `Result<T, String>` (String is frontend error message)
- Use `#[command]` macro
- Register in `lib.rs` `invoke_handler!` macro

### Error Handling
- **Frontend-friendly**: `Err("User already exists")` not `Err(DatabaseError::Conflict)`
- **Log details**: `error!("Failed to insert user {}: {}", username, e)`
- **Security**: Never leak internal paths or stack traces

### State Access
All state is shared `Arc<RwLock<T>>`:

```rust
// Read access
let auth = state.auth.read().await;
let token = auth.access_token.clone();

// Write access
let mut auth = state.auth.write().await;
auth.user = Some(user);
```

**Gotcha:** Avoid holding locks across `.await` points (can deadlock).

### Event Emission
Commands can emit events to frontend:

```rust
app.emit("voice:session_state", SessionStateEvent { epoch, state })?;
```

Frontend listens:
```typescript
import { listen } from '@tauri-apps/api/event';
listen('voice:session_state', (event) => console.log(event.payload));
```

## Module Details

### `auth.rs`
**Purpose:** User authentication and session management.

**Key Types:**
- `LoginRequest` / `RegisterRequest`: Frontend input
- `TokenResponse`: Server `/auth/login` response
- `UserResponse`: Server `/auth/me` response

**Flow (Login):**
1. `POST {server_url}/auth/login` with credentials
2. Receive `access_token` + `refresh_token`
3. `GET {server_url}/auth/me` to fetch user profile
4. Store tokens in `AppState.auth`
5. Store refresh token in OS keyring (keyring-rs)

**Flow (OIDC login, `oidc_authorize`, C29 step 8, `oidc_delivery.rs`):**
1. Bind LP's `loopback_post::bind()` (`127.0.0.1:0`, draws `callback_path`), then a verifier (`oidc_loopback::new_secret`)
2. `GET /auth/oidc/authorize/{slug}?loopback_port=P&callback_path=<path>&client_challenge=<S256(verifier)>` with `X-Kaiku-Client: desktop` (no `redirect_uri`; a redirect is refused); the server answers `{url, flow_id}`; only an `https` provider URL (or `http` on a loopback host, no userinfo) is opened, in the browser of "Browser for passkey sign-in" (`open_browser_with`)
3. `loopback_post::wait_for_post` (5 min, 2 s per connection) for the hand-off page's form POST with that `flow_id` and `code` (or `error`)
4. `SessionManager::exchange_oidc_code` → `POST /auth/oidc/desktop/exchange {code, verifier}` → `LoginStep` (the verifier stays as the attempt's collection secret)
The request OIDC factor (`request_oidc_factor`) runs the same delivery with `POST /auth/account-requests/oidc/authorize/{provider_id}` and returns `{oidc_code}`. The link flow (`oidc_link_identity`) keeps the GET listener and per-flow value of `oidc_loopback` (`?link_code=` / `?link_error=`) and redeems the one-time code with the signed-in session at `POST /auth/me/identities/link`; only that answer links the identity. Start and completion go to the session's own server (address and token from one read of `state.auth`, never an address from the webview); an access token that expired meanwhile is refreshed once for the completion (a 401 leaves the code unspent); a sign-out, another account or another server meanwhile ends the link with `OIDC_LINK_INVALID` without sending anything, and only a provider URL `oidc_delivery::provider_url` accepts is opened.
Failures with a server code are returned as the bare code (`OIDC_CLIENT_OUTDATED`, `OIDC_HANDOFF_INVALID`, `OIDC_PROVIDER_ERROR`, `OIDC_EXCHANGE_FAILED`, `OIDC_ACCOUNT_NOT_FOUND`, `IDENTITY_ALREADY_LINKED`, `OIDC_LINK_INVALID`), else `OIDC_TIMEOUT`, `PASSKEY_BROWSER_FAILED` or `OIDC_FAILED`; the webview maps them with `nativeSsoError` + `SSO_ERRORS`. A failed `accept()` backs off 50 ms.

**Security:**
- Access token: In-memory only (15min expiry)
- Refresh token: OS keyring (persistent across restarts)
- Never log tokens
- Clear keyring on logout

### `voice.rs`
**Purpose:** Voice channel lifecycle and WebRTC signaling.

**Key Commands:**
- `begin_voice_session()`: next voice session epoch (native counter, shared by reloads and windows); allocating one cancels nothing
- `join_voice(channel_id, epoch?)`: Initialize WebRTC + Audio, send `VoiceJoin` event. Cancelled (`VOICE_JOIN_CANCELLED`) once the leave of its session raised the floor (`VoiceEpochGate`); rechecked after the socket lock and before each send. Emits `voice:session_state {epoch, state}`
- `leave_voice(silent?, epoch?)`: Stop audio, disconnect WebRTC, send `VoiceLeave` event (not when `silent`). `epoch` names the session to end: its join (and older ones) is cancelled, and a newer native session is left alone (`leave_applies`); without `epoch` everything ends. The teardown runs as its own task (it completes even if the window stops waiting), each step bounded to 3 s, ordered with later joins by the voice lock
- `voice_probe(epoch?)`: whether the publisher connection of that session is connected right now, read from the peer connection itself (used after the computer slept, before the app trusts what it remembers)
- `handle_voice_offer(sdp)`: Process server SDP offer, return SDP answer
- `handle_voice_ice_candidate(candidate)`: Add ICE candidate from server
- `set_mute(muted)` / `set_deafen(deafened)`: Audio state
- `get_audio_devices()`: Enumerate microphones/speakers
- `start_mic_test()` / `get_mic_level()`: Microphone test UI

**Flow (Join Voice):**
1. Initialize `VoiceState` (WebRTC + Audio)
2. Set up callbacks: ICE candidates → WebSocket, state changes → frontend events
3. Send `VoiceJoin` event to server via WebSocket
4. Server responds with `VoiceOffer` (SDP)
5. `handle_voice_offer()` creates SDP answer, sends via `VoiceAnswer` event
6. Server sends ICE candidates via `VoiceIceCandidate` events
7. WebRTC connects, audio starts flowing

**Critical:** Audio and WebRTC initialized lazily on first `join_voice()` call.

### `settings.rs`
**Purpose:** User preferences persistence.

**Not Yet Implemented:** Currently stubs. Future: Store in local DB or JSON file.

**Planned Settings:**
- Audio device selection
- Input/output volume
- PTT keybind
- Theme
- Notification preferences

### `websocket.rs`
**Purpose:** WebSocket lifecycle and event subscriptions.

**Key Commands:**
- `ws_connect(server_url, token)`: Establish WebSocket connection
- `ws_disconnect()`: Close connection
- `ws_status()`: Get connection state
- `ws_subscribe(channel_id)` / `ws_unsubscribe(channel_id)`: Message events
- `ws_typing(channel_id)` / `ws_stop_typing(channel_id)`: Typing indicators
- `ws_ping()`: Keepalive

**Pattern:** Commands interact with `AppState.websocket` (WebSocketManager). Server events are forwarded to frontend via `app.emit()`.

## Testing

### Unit Testing
Not yet implemented for commands (require mock AppState).

**Future Pattern:**
```rust
#[cfg(test)]
mod tests {
    async fn mock_app_state() -> AppState { /* ... */ }

    #[tokio::test]
    async fn test_login_success() {
        let state = mock_app_state().await;
        // ...
    }
}
```

### Integration Testing
Test from frontend (TypeScript):
```typescript
import { invoke } from '@tauri-apps/api/core';

test('login flow', async () => {
    const user = await invoke('login', {
        request: { server_url: 'https://example.com', username: 'test', password: 'pass' }
    });
    expect(user.username).toBe('test');
});
```

## Common Issues

### "Failed to invoke command" Error
- **Cause:** Command not registered in `lib.rs` `invoke_handler!` macro
- **Fix:** Add command to the macro list
- **Check:** `cd client && bun run lint:tauri-commands` (runs in CI) lists every
  `invoke("…")` name missing from `generate_handler!`

### Serialization Errors
- **Cause:** Type mismatch between frontend and Rust (e.g., `number` vs `string`)
- **Fix:** Use `serde` `#[serde(rename)]` / `#[serde(default)]` attributes
- **Debug:** Check browser console for JSON payload

### Deadlocks
- **Cause:** Holding `RwLock` across `.await` point
- **Bad:**
  ```rust
  let auth = state.auth.read().await;
  do_async_thing().await; // Still holding lock!
  ```
- **Good:**
  ```rust
  let token = {
      let auth = state.auth.read().await;
      auth.access_token.clone()
  }; // Lock dropped
  do_async_thing().await;
  ```

## Future Improvements

1. **Command Middleware**: Rate limiting, logging, auth checks
2. **Mock Testing**: AppState builder for unit tests
3. **Command Documentation**: Auto-generate TypeScript types from Rust signatures
4. **Streaming Responses**: For large data (e.g., message history)

## Related Documentation

- [Frontend Commands](../../src/lib/api/commands.ts) — TypeScript wrappers
- [AppState](../lib.rs) — Shared application state
- [WebSocket Events](../network/websocket.rs) — Real-time event types
