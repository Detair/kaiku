//! `Kaiku` Desktop Client Library
//!
//! Tauri backend for the desktop application.

#[cfg(target_os = "linux")]
mod appimage;
mod audio;
mod capture;
mod commands;
mod crypto;
mod instance;
mod keystore;
#[cfg(target_os = "linux")]
mod locale;
mod navigation;
mod network;
mod presence;
mod session;
mod tray;
mod video;
mod voice;
mod webrtc;

use std::sync::atomic::AtomicUsize;
use std::sync::Arc;

use audio::AudioHandle;
use commands::clipboard::ClipboardGuard;
use commands::screen_share::{LiveShare, PreparedShare, ShareSlot};
use commands::settings::UiState;
use commands::webcam::{PreparedWebcam, WebcamPipeline};
use network::WebSocketManager;
use reqwest::Client as HttpClient;
use serde::{Deserialize, Serialize};
use tauri::Manager;
use tokio::sync::{mpsc, Mutex, RwLock};
use webrtc::WebRtcClient;

/// Run the Tauri application.
pub fn run() {
    #[cfg(target_os = "linux")]
    {
        locale::avoid_c_locale();
        appimage::prefer_system_libraries();
    }

    // Before a window opens or anything touches the stored login: a second
    // start shows the window of the running app and ends.
    let context = tauri::generate_context!();
    let directory = instance::directory(&context.config().identifier);
    let mut running = match instance::claim(directory.as_deref()) {
        instance::Start::First(running) => running,
        instance::Start::Second => return,
    };

    // Initialize Sentry only when DSN is configured
    let _sentry_guard = std::env::var("SENTRY_DSN_CLIENT")
        .ok()
        .filter(|dsn| !dsn.is_empty())
        .map(|dsn| {
            sentry::init((
                dsn,
                sentry::ClientOptions::new()
                    .maybe_release(sentry::release_name!())
                    .environment(
                        std::env::var("APP_ENV").unwrap_or_else(|_| "development".to_string()),
                    )
                    .sample_rate(1.0)
                    .traces_sample_rate(0.05)
                    .send_default_pii(false)
                    .auto_session_tracking(true),
            ))
        });

    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .plugin(navigation::plugin())
        .setup(move |app| {
            // Initialize logging
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "vc_client=debug".into()),
                )
                .init();

            tracing::info!("Kaiku Client starting");

            // Pick the TLS crypto provider once, before any `wss://` handshake.
            network::websocket::install_crypto_provider();

            // Set keyring-core's default credential store before any Entry::new:
            // the platform-native store (Keychain on macOS, Credential Manager on
            // Windows, Secret Service on Linux), built in keystore.rs the same way
            // the `keyring` crate did, so existing entries stay readable. Linux
            // uses Secret Service, not the kernel keyutils store — keyutils
            // evicts on session end, which would lose the refresh token on reboot.
            if let Err(err) = keystore::use_native_store() {
                tracing::error!(error = %err, "keyring native-store init failed; auth refresh-token persistence will not work this session");
            }

            let handle = app.handle().clone();
            running.on_second_start(move || {
                let app = handle.clone();
                // Windows are changed on the main thread.
                let _ = handle.run_on_main_thread(move || tray::show_main_window(&app));
            });
            // Holds the instance lock until the process ends.
            app.manage(running);

            // Store app state
            let state = AppState::new();
            // Keep the access token fresh in the background (Rust-owned session).
            session::spawn_refresh_scheduler(app.handle().clone(), state.session.clone());
            app.manage(state);

            // Store clipboard guard
            app.manage(Arc::new(ClipboardGuard::new()));

            // Start presence polling service
            presence::start_presence_service(app.handle().clone());

            // System tray: icon, menu, unread badge target. A failed build leaves
            // `TrayState::built` false, so closing the window does not hide it.
            app.manage(tray::TrayState::default());
            if let Err(err) = tray::setup_tray(app.handle()) {
                tracing::error!(error = %err, "Failed to set up system tray");
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            // Close-to-tray for the MAIN window: hides to the tray when one is
            // usable (with a notice while in voice); without a tray it minimizes
            // during a call and quits otherwise. Focus re-checks the tray host in
            // the background. Other windows (screen-share pop-outs) close normally.
            if window.label() == "main" {
                match event {
                    tauri::WindowEvent::CloseRequested { api, .. } => {
                        api.prevent_close();
                        tray::handle_main_close(window);
                    }
                    tauri::WindowEvent::Focused(true) => {
                        tray::sync_menu_to_report(window.app_handle());
                        tray::refresh_host_availability(window.app_handle());
                    }
                    _ => {}
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            // Auth commands
            commands::auth::login,
            commands::auth::logout,
            commands::auth::get_current_user,
            commands::auth::abandon_restore,
            commands::auth::get_auth_info,
            commands::auth::refresh_session,
            commands::auth::session_request,
            commands::auth::register,
            commands::auth::oidc_authorize,
            commands::auth::oidc_cancel,
            commands::auth::oidc_link_identity,
            commands::login_flow::login_attempt_create,
            commands::login_flow::login_attempt_poll,
            commands::login_flow::login_attempt_collect,
            commands::login_flow::login_attempt_totp,
            commands::login_flow::login_attempt_cancel,
            commands::login_flow::login_attempt_discard_session,
            commands::pre_session::account_request_start,
            commands::pre_session::request_oidc_factor,
            commands::pre_session::pre_session_request,
            commands::pre_session::pending_registration,
            commands::passkey::passkey_sign_in,
            commands::passkey::passkey_step_up,
            commands::passkey::passkey_cancel,
            // Voice commands
            commands::voice::begin_voice_session,
            commands::voice::join_voice,
            commands::voice::leave_voice,
            commands::voice::set_mute,
            commands::voice::set_deafen,
            commands::voice::set_vad_config,
            commands::voice::set_noise_suppression,
            commands::voice::handle_voice_publisher_answer,
            commands::voice::handle_voice_subscriber_offer,
            commands::voice::handle_voice_ice_candidate,
            commands::voice::start_mic_test,
            commands::voice::stop_mic_test,
            commands::voice::get_mic_level,
            commands::voice::get_audio_devices,
            commands::voice::set_input_device,
            commands::voice::set_output_device,
            commands::voice::set_user_volume,
            commands::voice::is_in_voice,
            commands::voice::get_voice_channel,
            commands::voice::voice_connection_stats,
            commands::voice::voice_probe,
            commands::voice::subscribe_video_frames,
            commands::voice::unsubscribe_video_frames,
            commands::voice::ack_video_frame,
            // Tray commands
            commands::tray::tray_set_unread,
            commands::tray::set_tray_voice_state,
            // Screen share commands
            commands::screen_share::enumerate_capture_sources,
            commands::screen_share::prepare_screen_share,
            commands::screen_share::start_screen_share,
            commands::screen_share::stop_screen_share,
            commands::screen_share::get_screen_share_status,
            // Webcam commands
            commands::webcam::prepare_webcam,
            commands::webcam::start_webcam,
            commands::webcam::stop_webcam,
            commands::webcam::enumerate_webcam_devices_cmd,
            // Settings commands
            commands::settings::get_default_server_url,
            commands::settings::get_settings,
            commands::settings::update_settings,
            commands::settings::get_ui_state,
            commands::settings::update_category_collapse,
            // WebSocket commands
            commands::websocket::ws_connect,
            commands::websocket::ws_disconnect,
            commands::websocket::ws_status,
            commands::websocket::ws_send,
            commands::websocket::ws_reconnect_now,
            commands::websocket::ws_subscribe,
            commands::websocket::ws_unsubscribe,
            commands::websocket::ws_typing,
            commands::websocket::ws_stop_typing,
            commands::websocket::ws_ping,
            commands::websocket::ws_send_activity,
            commands::websocket::ws_send_custom_status,
            // Crypto commands
            commands::crypto::get_server_settings,
            commands::crypto::get_backup_status,
            commands::crypto::generate_recovery_key,
            commands::crypto::create_backup,
            commands::crypto::restore_backup,
            // E2EE commands
            commands::crypto::get_e2ee_status,
            commands::crypto::init_e2ee,
            commands::crypto::encrypt_message,
            commands::crypto::decrypt_message,
            commands::crypto::mark_prekeys_published,
            commands::crypto::generate_prekeys,
            commands::crypto::needs_prekey_upload,
            commands::crypto::get_our_curve25519_key,
            // Megolm commands
            commands::crypto::create_megolm_session,
            commands::crypto::encrypt_group_message,
            commands::crypto::add_inbound_group_session,
            commands::crypto::decrypt_group_message,
            // Presence commands
            commands::presence::scan_processes,
            commands::presence::scan_all_processes,
            commands::presence::get_known_games,
            commands::presence::set_activity_sharing_enabled,
            commands::presence::is_activity_sharing_enabled,
            // Sound commands
            commands::sound::play_sound,
            commands::sound::get_available_sounds,
            // Clipboard commands
            commands::clipboard::secure_copy,
            commands::clipboard::secure_paste,
            commands::clipboard::clear_clipboard,
            commands::clipboard::extend_clipboard_timeout,
            commands::clipboard::get_clipboard_status,
            commands::clipboard::update_clipboard_settings,
            commands::clipboard::get_clipboard_settings,
        ])
        .build(context)
        .expect("error while building tauri application")
        .run(|app, event| {
            // macOS: clicking the Dock icon while the window is hidden shows it.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                tray::show_main_window(app);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (app, event);
        });
}

/// User status.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum UserStatus {
    Online,
    Away,
    Busy,
    #[default]
    Offline,
}

/// User profile (public info).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub avatar_url: Option<String>,
    pub status: UserStatus,
    pub email: Option<String>,
    pub mfa_enabled: bool,
}

/// Authentication state read by the REST proxy commands.
///
/// Tokens are written only by [`session::SessionManager`], which also owns the refresh
/// token (never stored here).
#[derive(Debug, Default)]
pub struct AuthState {
    pub access_token: Option<String>,
    pub user: Option<User>,
    pub server_url: Option<String>,
}

/// Voice connection state.
pub struct VoiceState {
    /// WebRTC client for peer connection.
    pub webrtc: WebRtcClient,
    /// Audio handle for capture/playback (Send + Sync).
    pub audio: AudioHandle,
    /// Current channel ID if connected.
    pub channel_id: Option<String>,
    /// Epoch of the voice session that holds the WebRTC connection (set by
    /// the join that created it): a leave for an older session leaves it.
    pub session_epoch: Option<u64>,
    /// Sender for encoded audio to WebRTC.
    pub audio_tx: Option<mpsc::Sender<audio::EncodedFrame>>,
    /// The one screen share (prepared until the server accepts it, then live).
    pub shares: ShareSlot<PreparedShare, LiveShare>,
    /// Camera prepared but not yet accepted by the server.
    pub prepared_webcam: Option<PreparedWebcam>,
    /// Active webcam pipeline, if any.
    pub webcam: Option<WebcamPipeline>,
    /// Publisher negotiation (one offer at a time, with a deadline).
    pub negotiation: webrtc::PublisherNegotiation,
    /// Publications whose track waits for an applied answer.
    pub unconfirmed: Vec<commands::video_negotiation::Waiting>,
    /// Audio mixer for combining remote subscriber tracks.
    pub audio_mixer: Option<voice::audio_mixer::AudioMixer>,
    /// Handles for active video decode tasks (aborted on leave).
    pub video_tasks: Arc<tokio::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>>,
    /// Number of currently active video decode streams.
    pub active_video_count: Arc<AtomicUsize>,
    /// Open views of decoded video per stream (`subscribe_video_frames` /
    /// `unsubscribe_video_frames`), looked up by the decode tasks per packet.
    pub video_frame_sinks: voice::frame_buffer::FrameSinks,
    /// Per-track receive jitter estimates, fed by audio decode tasks and read
    /// by the `voice_connection_stats` command.
    pub connection_stats: voice::connection_stats::ConnectionStatsRegistry,
    /// Per-person playback volume, shared with every call's audio mixer.
    pub user_gains: voice::audio_mixer::UserGains,
}

impl VoiceState {
    fn new() -> Result<Self, String> {
        let webrtc = WebRtcClient::new().map_err(|e| e.to_string())?;
        let audio = AudioHandle::new().map_err(|e| e.to_string())?;
        Ok(Self {
            webrtc,
            audio,
            channel_id: None,
            session_epoch: None,
            audio_tx: None,
            shares: ShareSlot::default(),
            prepared_webcam: None,
            webcam: None,
            negotiation: webrtc::PublisherNegotiation::default(),
            unconfirmed: Vec::new(),
            audio_mixer: None,
            video_tasks: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            active_video_count: Arc::new(AtomicUsize::new(0)),
            video_frame_sinks: voice::frame_buffer::FrameSinks::default(),
            connection_stats: voice::connection_stats::ConnectionStatsRegistry::new(),
            user_gains: voice::audio_mixer::UserGains::default(),
        })
    }
}

/// Application state shared across commands.
pub struct AppState {
    /// HTTP client for API requests.
    pub http: HttpClient,
    /// Authentication state (mirror of the session for older commands).
    pub auth: Arc<RwLock<AuthState>>,
    /// Owner of tokens, keyring entry and refresh.
    pub session: Arc<session::SessionManager>,
    /// WebSocket connection manager.
    pub websocket: Arc<RwLock<Option<WebSocketManager>>>,
    /// Voice state.
    pub voice: Arc<RwLock<Option<VoiceState>>>,
    /// Cancels voice joins of sessions the frontend already ended (C32).
    pub voice_gate: Arc<commands::voice::VoiceEpochGate>,
    /// E2EE crypto manager.
    /// Uses `Mutex` instead of `RwLock` because `rusqlite::Connection` is `Send` but not `Sync`.
    pub crypto: Arc<Mutex<Option<crypto::CryptoManager>>>,
    /// Cached UI state (category collapse). Lazy-loaded from disk on first access.
    pub ui_state: Arc<Mutex<Option<UiState>>>,
}

/// Requests carry passwords and tokens for the server the person chose: a
/// redirect to another address (or down to http) is not followed, its answer
/// counts as an error.
fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let same = attempt
            .previous()
            .last()
            .is_some_and(|from| from.origin() == attempt.url().origin());
        if same && attempt.previous().len() <= 5 {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

#[cfg(test)]
mod redirect_tests {
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn a_redirect_to_another_server_gets_nothing() {
        let (chosen, other) = (MockServer::start().await, MockServer::start().await);
        for (from, to) in [
            ("/away", format!("{}/login", other.uri())),
            ("/here", "/login".into()),
        ] {
            Mock::given(path(from))
                .respond_with(ResponseTemplate::new(307).insert_header("location", to.as_str()))
                .mount(&chosen)
                .await;
        }
        for server in [&chosen, &other] {
            Mock::given(path("/login"))
                .respond_with(ResponseTemplate::new(200))
                .mount(server)
                .await;
        }
        let http = reqwest::Client::builder()
            .redirect(super::same_origin_redirects())
            .build()
            .unwrap();
        let post = |p: &str| {
            http.post(format!("{}{p}", chosen.uri()))
                .body("secret")
                .send()
        };
        assert_eq!(post("/away").await.unwrap().status(), 307);
        assert!(other.received_requests().await.unwrap().is_empty());
        assert_eq!(post("/here").await.unwrap().status(), 200);
    }
}

impl AppState {
    fn new() -> Self {
        let http = HttpClient::builder()
            .redirect(same_origin_redirects())
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("Failed to create HTTP client");

        let auth = Arc::new(RwLock::new(AuthState::default()));
        let session = Arc::new(session::SessionManager::new(
            http.clone(),
            Arc::new(session::KeyringTokenStore),
            auth.clone(),
        ));

        Self {
            http,
            auth,
            session,
            websocket: Arc::new(RwLock::new(None)),
            voice: Arc::new(RwLock::new(None)),
            voice_gate: Arc::new(commands::voice::VoiceEpochGate::default()),
            crypto: Arc::new(Mutex::new(None)),
            ui_state: Arc::new(Mutex::new(None)),
        }
    }

    /// Initialize voice state if not already initialized.
    pub async fn init_voice(&self) -> Result<(), String> {
        let mut voice = self.voice.write().await;
        if voice.is_none() {
            *voice = Some(VoiceState::new()?);
        }
        Ok(())
    }

    /// Get voice state, initializing if needed.
    pub async fn ensure_voice(&self) -> Result<(), String> {
        self.init_voice().await
    }

    /// Get the server URL if authenticated.
    pub async fn server_url(&self) -> Option<String> {
        self.auth.read().await.server_url.clone()
    }

    /// Get the access token if authenticated.
    pub async fn access_token(&self) -> Option<String> {
        self.auth.read().await.access_token.clone()
    }

    /// Check if authenticated.
    pub async fn is_authenticated(&self) -> bool {
        self.auth.read().await.access_token.is_some()
    }
}
