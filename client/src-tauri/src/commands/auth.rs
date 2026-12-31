//! Authentication Commands
//!
//! Thin wrappers around [`crate::session::SessionManager`], which owns the
//! tokens. No command returns the refresh token to the webview.

use serde::Deserialize;
use tauri::{command, State};
use tracing::info;

use crate::session::{AuthInfo, RegisterRequest, SessionError, SessionRestoreResult};
use crate::AppState;

/// Login request from frontend (C27: no `mfa_code`; the TOTP step is its own call).
#[derive(Deserialize)]
pub struct LoginRequest {
    pub server_url: String,
    pub username: String,
    pub password: String,
}

// Neither the typed name (people type passwords into that box) nor the password.
impl std::fmt::Debug for LoginRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginRequest")
            .field("server_url", &self.server_url)
            .finish_non_exhaustive()
    }
}

/// Username + password (F3). Returns the `LoginStep` JSON (never a session);
/// the attempt's verifier stays in Rust.
#[command]
pub async fn login(
    state: State<'_, AppState>,
    request: LoginRequest,
) -> Result<serde_json::Value, String> {
    info!("Attempting to sign in");
    state
        .session
        .login(&request.server_url, &request.username, &request.password)
        .await
        .map_err(|e| e.to_string())
}

/// Register a new user (F8): `{user_id, username, ticket_expires_at}`, no
/// session; the registration ticket stays in Rust.
#[command]
pub async fn register(
    state: State<'_, AppState>,
    request: RegisterRequest,
) -> Result<serde_json::Value, String> {
    info!("Attempting to register");
    state
        .session
        .register(request)
        .await
        .map_err(|e| e.to_string())
}

/// Logout and clear credentials.
#[command]
pub async fn logout(state: State<'_, AppState>) -> Result<(), String> {
    info!("Logging out");
    let result = state.session.logout().await.map_err(|e| e.to_string());
    // Clear crypto state — drops Megolm sessions, Olm account, closes SQLite
    *state.crypto.lock().await = None;
    result
}

/// Get the current user, restoring the session from the keyring if needed.
#[command]
pub async fn get_current_user(state: State<'_, AppState>) -> Result<SessionRestoreResult, String> {
    Ok(state.session.restore().await)
}

/// The person signs in instead of waiting for the restore: whatever it has
/// brought or still brings is not used.
#[command]
pub async fn abandon_restore(state: State<'_, AppState>) -> Result<(), String> {
    info!("Session restore given up for a sign-in");
    state.session.abandon_restore().await;
    Ok(())
}

/// Base URL and access token for webview-side requests (REST, uploads).
#[command]
pub async fn get_auth_info(state: State<'_, AppState>) -> Result<Option<AuthInfo>, String> {
    Ok(state.session.auth_info())
}

/// Refresh the access token now. `None` means the session has ended.
#[command]
pub async fn refresh_session(state: State<'_, AppState>) -> Result<Option<AuthInfo>, String> {
    match state.session.refresh().await {
        Ok(info) => Ok(Some(info)),
        Err(SessionError::Expired) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

/// Session-management requests that need the refresh token (allowlisted).
#[command]
pub async fn session_request(
    state: State<'_, AppState>,
    method: String,
    path: String,
    body: Option<serde_json::Value>,
) -> Result<serde_json::Value, String> {
    state
        .session
        .session_request(&method, &path, body)
        .await
        .map_err(|e| e.to_string())
}

/// The `tauri-plugin-shell` program for the passkey browser setting
/// (`None` = the system default).
#[allow(deprecated)] // tauri-plugin-shell::open is deprecated in favor of tauri-plugin-opener
pub const fn browser_program(
    browser: super::settings::PasskeyBrowser,
) -> Option<tauri_plugin_shell::open::Program> {
    use tauri_plugin_shell::open::Program;

    use super::settings::PasskeyBrowser;
    match browser.validated() {
        PasskeyBrowser::System => None,
        PasskeyBrowser::Chromium => Some(Program::Chromium),
        PasskeyBrowser::Chrome => Some(Program::Chrome),
        PasskeyBrowser::Firefox => Some(Program::Firefox),
        PasskeyBrowser::Safari => Some(Program::Safari),
    }
}

/// Open `url` in the system browser, or in the browser chosen under
/// "Browser for passkey sign-in" (DC14).
pub fn open_browser_with(
    app_handle: &tauri::AppHandle,
    url: &str,
    browser: super::settings::PasskeyBrowser,
) -> Result<(), String> {
    #[allow(deprecated)] // tauri-plugin-shell::open is deprecated in favor of tauri-plugin-opener
    {
        use tauri_plugin_shell::ShellExt;
        app_handle
            .shell()
            .open(url, browser_program(browser))
            .map_err(|e| format!("Failed to open browser: {e}"))
    }
}

/// Desktop SSO sign-in (F3 variant, C27, C29 step 8).
///
/// LP's loopback listener is bound first, the start sends `loopback_port`,
/// `callback_path` and `client_challenge` (no `redirect_uri`), the provider
/// opens in the browser chosen under "Browser for passkey sign-in", and the
/// server's hand-off page posts a one-time code to the listener. The code is
/// redeemed with the verifier; the answer is the `LoginStep` (confirmed like a
/// password), the verifier stays in Rust as the attempt's collection secret.
/// See [`super::oidc_delivery`].
/// `attempt_id` names the flow for `oidc_cancel`.
#[command]
pub async fn oidc_authorize(
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
    server_url: String,
    provider_slug: String,
    attempt_id: String,
) -> Result<serde_json::Value, String> {
    info!("Starting OIDC flow for provider: {}", provider_slug);
    let browser = super::settings::load_settings(&app_handle)
        .await
        .map(|s| s.passkey_browser)
        .unwrap_or_default();
    let step = super::oidc_delivery::with_attempt(&attempt_id, async |attempt| {
        super::oidc_delivery::sign_in(
            &state.session,
            attempt,
            server_url.trim_end_matches('/'),
            &provider_slug,
            |url| open_browser_with(&app_handle, url, browser),
            super::oidc_delivery::OIDC_LISTEN_MAX,
        )
        .await
    })
    .await?;
    info!("OIDC sign-in needs its confirmation step");
    Ok(step)
}

/// Cancel a running desktop OIDC flow (sign-in or request factor): it opens
/// no browser, redeems nothing and keeps nothing after this.
#[command]
pub fn oidc_cancel(attempt_id: String) {
    super::reauth::registry().cancel(&attempt_id);
}

/// Link an additional external (OIDC) identity to the signed-in account (desktop).
///
/// The signed-in session decides which server is asked; the webview names only
/// the provider. Returns `Ok(())` once the server has linked the identity; an
/// `Err(code)` (e.g. `IDENTITY_ALREADY_LINKED`) is worded by the webview. See
/// [`super::oidc_link`].
#[command]
pub async fn oidc_link_identity(
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
    provider_slug: String,
) -> Result<(), String> {
    info!(
        "Starting OIDC identity link for provider: {}",
        provider_slug
    );
    super::oidc_link::link(&state.session, &state.auth, &provider_slug, |url| {
        open_browser_with(&app_handle, url, super::settings::PasskeyBrowser::System)
    })
    .await?;
    info!("OIDC identity linked: {}", provider_slug);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a person types when signing in or registering is in no log line
    /// of these commands and in no debug output of their requests.
    #[test]
    fn typed_names_and_passwords_are_not_logged() {
        let login: LoginRequest = serde_json::from_value(serde_json::json!({
            "server_url": "https://chat.example", "username": "typed-name", "password": "typed-pw"
        }))
        .unwrap();
        let register: RegisterRequest = serde_json::from_value(serde_json::json!({
            "server_url": "https://chat.example", "username": "typed-name", "password": "typed-pw",
            "email": "typed-mail", "display_name": "typed-display", "setup_code": "typed-code"
        }))
        .unwrap();
        for shown in [format!("{login:?}"), format!("{register:?}")] {
            assert!(shown.contains("https://chat.example"), "{shown}");
            assert!(!shown.contains("typed"), "{shown}");
        }
        let source = include_str!("auth.rs");
        let commands = source.split("mod tests").next().unwrap();
        assert!(commands.contains("info!("));
        for log in [
            "trace!(",
            "debug!(",
            "info!(",
            "warn!(",
            "error!(",
            "event!(",
            "print!(",
            "println!(",
        ] {
            for call in commands.split(log).skip(1) {
                let arguments = call.split(");").next().unwrap();
                assert!(!arguments.contains("request"), "{log}{arguments}");
            }
        }
        assert!(!commands.contains("instrument"), "spans record arguments");
    }
}
