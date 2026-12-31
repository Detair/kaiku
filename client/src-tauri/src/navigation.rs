//! Which pages the main window may show: only the app itself.
//!
//! A web page in the app's window would have no address bar, so nobody could
//! tell it from Kaiku. Links to web pages and mail addresses open in the
//! system's own programs; anything else goes nowhere.

use tauri::plugin::{Builder, TauriPlugin};
use tauri::{Manager, Runtime, Url};
use tracing::{info, warn};

/// What happens with a page the main window is about to load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Destination {
    /// The app itself: load it.
    App,
    /// A web page or mail address: open it outside.
    Outside,
    /// Anything else: load nothing.
    Nowhere,
}

/// The addresses the app itself is served from.
#[derive(Debug, Default, Clone, Copy)]
struct AppAddress<'a> {
    /// The frontend's address in development builds.
    dev_server: Option<&'a Url>,
    /// `useHttpsScheme` of the main window: Windows serves the app from
    /// `https://tauri.localhost` instead of `http://tauri.localhost`.
    https: bool,
}

impl AppAddress<'_> {
    /// Whether `url` is a page of the app.
    fn owns(self, url: &Url) -> bool {
        match url.scheme() {
            // Linux and macOS.
            "tauri" => url.host_str() == Some("localhost"),
            "http" | "https" => {
                let windows_scheme = if self.https { "https" } else { "http" };
                (cfg!(windows)
                    && url.scheme() == windows_scheme
                    && url.host_str() == Some("tauri.localhost")
                    && url.port().is_none())
                    || self
                        .dev_server
                        .is_some_and(|dev| dev.origin() == url.origin())
            }
            _ => false,
        }
    }
}

fn destination(url: &Url, app: AppAddress<'_>) -> Destination {
    let is_app = match url.scheme() {
        "about" => url.path() == "blank",
        // A file the app made itself (a saved recovery key, an export).
        "blob" => Url::parse(url.path()).is_ok_and(|inner| app.owns(&inner)),
        _ => app.owns(url),
    };
    if is_app {
        Destination::App
    } else if matches!(url.scheme(), "http" | "https" | "mailto") {
        Destination::Outside
    } else {
        Destination::Nowhere
    }
}

/// Applies [`destination`] to every page load of the main window.
pub fn plugin<R: Runtime>() -> TauriPlugin<R> {
    Builder::new("navigation")
        .on_navigation(|webview, url| {
            if webview.label() != "main" {
                return true;
            }
            let app = webview.app_handle();
            let config = app.config();
            let address = AppAddress {
                dev_server: config.build.dev_url.as_ref().filter(|_| tauri::is_dev()),
                https: config
                    .app
                    .windows
                    .iter()
                    .any(|w| w.label == "main" && w.use_https_scheme),
            };
            match destination(url, address) {
                Destination::App => true,
                Destination::Outside => {
                    info!("Opening a link outside the app");
                    open_outside(app, url);
                    false
                }
                Destination::Nowhere => {
                    warn!(
                        scheme = url.scheme(),
                        "The main window does not load this address"
                    );
                    false
                }
            }
        })
        .build()
}

fn open_outside<R: Runtime>(app: &tauri::AppHandle<R>, url: &Url) {
    #[allow(deprecated)] // tauri-plugin-shell::open is deprecated in favor of tauri-plugin-opener
    {
        use tauri_plugin_shell::ShellExt;
        if let Err(e) = app.shell().open(url.as_str(), None) {
            warn!(error = %e, "Could not open a link outside the app");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn of(url: &str, dev: Option<&str>) -> Destination {
        let dev = dev.map(|d| Url::parse(d).unwrap());
        let app = AppAddress {
            dev_server: dev.as_ref(),
            https: false,
        };
        destination(&Url::parse(url).unwrap(), app)
    }

    #[test]
    fn the_main_window_shows_only_the_app() {
        for app in [
            "tauri://localhost/",
            "tauri://localhost/login?returnUrl=%2F#x",
            "about:blank",
            "blob:tauri://localhost/0b5c",
        ] {
            assert_eq!(of(app, None), Destination::App, "{app}");
        }
        for outside in [
            "https://example.org/",
            "HTTPS://EXAMPLE.ORG/page",
            "http://example.org",
            "http://localhost:5173/",
            "https://tauri.localhost.example.org/",
            "mailto:someone@example.org",
        ] {
            assert_eq!(of(outside, None), Destination::Outside, "{outside}");
        }
        for nowhere in [
            "tauri://example.org/",
            "file:///etc/hostname",
            "data:text/html,hello",
            "blob:https://example.org/0b5c",
            "blob:about:blank",
            "blob:null/0b5c",
            "blob:blob:tauri://localhost/0b5c",
            "about:srcdoc",
            "other-app://open",
        ] {
            assert_eq!(of(nowhere, None), Destination::Nowhere, "{nowhere}");
        }
    }

    #[test]
    fn the_app_address_of_windows_is_the_app_only_there() {
        let expected = if cfg!(windows) {
            Destination::App
        } else {
            Destination::Outside
        };
        assert_eq!(of("http://tauri.localhost/login", None), expected);
        // Only with the scheme the app is served with.
        assert_eq!(
            of("https://tauri.localhost/login", None),
            Destination::Outside
        );
        let https = AppAddress {
            dev_server: None,
            https: true,
        };
        let at = |url: &str| destination(&Url::parse(url).unwrap(), https);
        assert_eq!(at("https://tauri.localhost/login"), expected);
        assert_eq!(at("http://tauri.localhost/login"), Destination::Outside);
        assert_eq!(
            of("http://tauri.localhost:8080/", None),
            Destination::Outside
        );
    }

    #[test]
    fn a_development_build_also_shows_its_dev_server() {
        let dev = Some("http://localhost:5173");
        assert_eq!(of("http://localhost:5173/login", dev), Destination::App);
        assert_eq!(of("http://localhost:8080/", dev), Destination::Outside);
        assert_eq!(of("https://example.org/", dev), Destination::Outside);
    }
}
