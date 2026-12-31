//! Linking a sign-in provider to the signed-in account (desktop).
//!
//! The start and the completion both go to the server of the signed-in
//! session, with that session's access token: address and token are read
//! together, so a token never reaches another server. The provider's callback
//! brings only a one-time code to the loopback listener (`oidc_loopback`);
//! the identity is linked when the same session has redeemed it. A sign-out,
//! another account or another server meanwhile ends the link with
//! `OIDC_LINK_INVALID`, and nothing is sent.

use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tracing::info;
use url::Url;

use super::oidc_delivery::{endpoint, provider_url, FAILED};
use super::oidc_loopback::{self, LinkCallback};
use crate::session::{normalize_server_url, SessionError, SessionManager};
use crate::AuthState;

/// The session that started the link is gone (also the server's code for an
/// unknown, used or foreign link code).
const LINK_INVALID: &str = "OIDC_LINK_INVALID";
const NOT_SIGNED_IN: &str = "Not signed in";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

const LINK_OK_PAGE: &str = "<html><body><h2>Almost done</h2><p>You can close this window and return to the app, which finishes linking.</p></body></html>";
const LINK_FAILED_PAGE: &str = "<html><body><h2>Linking failed</h2><p>You can close this window and return to the app.</p></body></html>";

/// The signed-in session a link belongs to.
struct LinkSession {
    server_url: String,
    access_token: String,
    user_id: String,
    /// The session manager's identity generation: another one is another
    /// session, also of the same account.
    generation: u64,
}

impl LinkSession {
    /// The current session, or `None` when nobody is signed in. Address,
    /// token and account come from one read of the state.
    async fn current(session: &SessionManager, auth: &RwLock<AuthState>) -> Option<Self> {
        let (server_url, access_token, user_id) = {
            let auth = auth.read().await;
            (
                auth.server_url.clone()?,
                auth.access_token.clone()?,
                auth.user.as_ref()?.id.clone(),
            )
        };
        Some(Self {
            server_url: normalize_server_url(&server_url).ok()?,
            access_token,
            user_id,
            // Read last: a new session raises it before it writes the state.
            generation: session.identity_generation(),
        })
    }

    /// The same session at the same server (its access token may be newer).
    fn is_same(&self, other: &Self) -> bool {
        self.server_url == other.server_url
            && self.user_id == other.user_id
            && self.generation == other.generation
    }
}

/// Link the provider `slug` to the signed-in account; `open` shows the
/// provider in the browser. Given up when the session ends or changes.
pub async fn link(
    session: &SessionManager,
    auth: &RwLock<AuthState>,
    slug: &str,
    open: impl Fn(&str) -> Result<(), String>,
) -> Result<(), String> {
    let start = LinkSession::current(session, auth)
        .await
        .ok_or(NOT_SIGNED_IN)?;
    tokio::select! {
        biased;
        () = session.identity_changed(start.generation) => {
            info!("The session changed; the open link is dropped");
            Err(LINK_INVALID.to_string())
        }
        result = run(session, auth, &start, slug, open) => result,
    }
}

async fn run(
    session: &SessionManager,
    auth: &RwLock<AuthState>,
    start: &LinkSession,
    slug: &str,
    open: impl Fn(&str) -> Result<(), String>,
) -> Result<(), String> {
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .build()
        .map_err(|e| format!("Failed to create HTTP client: {e}"))?;
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("Failed to bind localhost listener: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("Failed to get local address: {e}"))?
        .port();
    let flow = oidc_loopback::new_secret();
    let return_to = oidc_loopback::return_address(port, &flow);

    let url = start_link(&http, start, slug, &return_to).await?;
    open(&url)?;
    info!("Opened browser for OIDC link, waiting for callback...");

    let callback = oidc_loopback::wait_for_callback(
        &listener,
        &flow,
        oidc_loopback::CALLBACK_TIMEOUT,
        oidc_loopback::READ_DEADLINE,
        oidc_loopback::parse_link_callback,
        |result| match result {
            LinkCallback::Code(_) => LINK_OK_PAGE,
            LinkCallback::Error(_) => LINK_FAILED_PAGE,
        },
    )
    .await
    .map_err(|_| "Linking timed out (60s). Please try again.".to_string())?;
    let code = match callback {
        LinkCallback::Code(code) => code,
        // Bare server code (`IDENTITY_ALREADY_LINKED`, ...), mapped by the webview.
        LinkCallback::Error(code) => return Err(code),
    };

    // Only the session that started the link finishes it, at its server. Its
    // access token can have expired while the browser was open: the server
    // checks the bearer before it takes the code, so a 401 leaves the code
    // unspent and one try with a refreshed token follows.
    let mut now = still(session, auth, start).await?;
    let mut answer = finish_link(&http, &now, &code).await?;
    if answer.status() == reqwest::StatusCode::UNAUTHORIZED {
        session.refresh().await.map_err(|e| match e {
            SessionError::Expired => LINK_INVALID.to_string(),
            e => e.to_string(),
        })?;
        now = still(session, auth, start).await?;
        answer = finish_link(&http, &now, &code).await?;
    }
    if answer.status().is_success() {
        return Ok(());
    }
    Err(refusal_code(answer, "Linking").await)
}

/// The current session, only while it is the one that started the link.
async fn still(
    session: &SessionManager,
    auth: &RwLock<AuthState>,
    start: &LinkSession,
) -> Result<LinkSession, String> {
    LinkSession::current(session, auth)
        .await
        .filter(|now| now.is_same(start))
        .ok_or_else(|| LINK_INVALID.to_string())
}

/// Ask the session's server for the provider URL; it may answer `{"url"}` or
/// a redirect, which is not followed. Only an address that is safe to open in
/// the browser is returned (`https`, as for the sign-in).
async fn start_link(
    http: &reqwest::Client,
    session: &LinkSession,
    slug: &str,
    return_to: &str,
) -> Result<String, String> {
    let mut url: Url = endpoint(
        &session.server_url,
        &["auth", "me", "identities", "authorize", slug],
    )?;
    url.query_pairs_mut().append_pair("redirect_uri", return_to);
    let response = http
        .get(url)
        .bearer_auth(&session.access_token)
        .send()
        .await
        // Never the URL: its `redirect_uri` carries the per-flow value.
        .map_err(|e| format!("Failed to get authorize URL: {}", e.without_url()))?;
    let raw = if response.status().is_redirection() {
        response
            .headers()
            .get("location")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    } else if response.status().is_success() {
        let body: serde_json::Value = response
            .json()
            .await
            .map_err(|e| format!("Failed to parse authorize response: {}", e.without_url()))?;
        body["url"].as_str().map(str::to_string)
    } else {
        return Err(refusal_code(response, "Link authorize").await);
    };
    raw.as_deref()
        .and_then(provider_url)
        .ok_or_else(|| FAILED.to_string())
}

/// Redeem the one-time link code; only then is the identity linked.
async fn finish_link(
    http: &reqwest::Client,
    session: &LinkSession,
    code: &str,
) -> Result<reqwest::Response, String> {
    let url = endpoint(&session.server_url, &["auth", "me", "identities", "link"])?;
    http.post(url)
        .bearer_auth(&session.access_token)
        .json(&serde_json::json!({ "code": code }))
        .send()
        .await
        .map_err(|e| format!("Failed to finish linking: {}", e.without_url()))
}

/// The server's bare error code of a refused request, or a plain sentence
/// with the status when the body names none.
async fn refusal_code(response: reqwest::Response, what: &str) -> String {
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_string))
        .unwrap_or_else(|| format!("{what} failed ({status})"))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::*;
    use crate::session::store::MemoryTokenStore;

    const IDP: &str = "https://idp.example.com/auth?state=x";
    const ALICE: &str = "0192f0c0-0000-7000-8000-000000000001";
    const BOB: &str = "0192f0c0-0000-7000-8000-000000000002";
    const AUTHORIZE: &str = "/auth/me/identities/authorize/kc";
    const FINISH: &str = "/auth/me/identities/link";

    /// A Kaiku server that knows `user` (`/auth/me`) and lets sessions end.
    async fn server_of(user: &str) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/auth/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": user, "username": "someone", "display_name": "Someone", "email": null,
                "avatar_url": null, "status": "online", "mfa_enabled": false
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/auth/logout"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        server
    }

    fn manager() -> Arc<SessionManager> {
        Arc::new(SessionManager::new(
            reqwest::Client::new(),
            Arc::new(MemoryTokenStore::new()),
            Arc::new(RwLock::new(AuthState::default())),
        ))
    }

    async fn sign_in(m: &SessionManager, server: &MockServer, access: &str) {
        let tokens = json!({
            "access_token": access, "refresh_token": format!("rt-{access}"),
            "expires_in": 900, "token_type": "Bearer", "setup_required": false
        });
        m.adopt_tokens(&server.uri(), serde_json::from_value(tokens).unwrap())
            .await
            .unwrap();
    }

    /// Answers the start with `url` and keeps the app's return address.
    struct Start {
        url: &'static str,
        return_to: Arc<Mutex<Option<String>>>,
    }

    impl Respond for Start {
        fn respond(&self, request: &Request) -> ResponseTemplate {
            *self.return_to.lock().unwrap() = request
                .url
                .query_pairs()
                .find(|(k, _)| k == "redirect_uri")
                .map(|(_, v)| v.into_owned());
            ResponseTemplate::new(200).set_body_json(json!({ "url": self.url }))
        }
    }

    async fn mount_start(server: &MockServer, url: &'static str) -> Arc<Mutex<Option<String>>> {
        let return_to = Arc::new(Mutex::new(None));
        Mock::given(method("GET"))
            .and(path(AUTHORIZE))
            .respond_with(Start {
                url,
                return_to: return_to.clone(),
            })
            .mount(server)
            .await;
        return_to
    }

    async fn mount_finish(server: &MockServer, answer: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(path(FINISH))
            .respond_with(answer)
            .mount(server)
            .await;
    }

    /// What the provider's callback does: the browser goes to the app's
    /// return address with `query`.
    fn come_back(return_to: &Mutex<Option<String>>, query: &str) {
        let address = return_to.lock().unwrap().clone().expect("return address");
        let url = Url::parse(&format!("{address}&{query}")).unwrap();
        std::thread::spawn(move || {
            let port = url.port().unwrap();
            let mut s = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            let target = format!("{}?{}", url.path(), url.query().unwrap());
            write!(s, "GET {target} HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            let _ = s.read_to_end(&mut Vec::new());
        });
    }

    /// Requests with a bearer that reached `server` on the link routes.
    async fn link_requests(server: &MockServer) -> Vec<(String, String)> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path().starts_with("/auth/me/identities"))
            .map(|r| {
                let bearer = r.headers.get("authorization").unwrap().to_str().unwrap();
                (r.url.path().to_string(), bearer.to_string())
            })
            .collect()
    }

    #[tokio::test]
    async fn the_session_starts_and_finishes_at_its_own_server() {
        let server = server_of(ALICE).await;
        let return_to = mount_start(&server, IDP).await;
        Mock::given(method("POST"))
            .and(path(FINISH))
            .and(header("authorization", "Bearer at-1"))
            .and(body_json(json!({ "code": "one-time" })))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let m = manager();
        sign_in(&m, &server, "at-1").await;
        let opened = Mutex::new(Vec::new());
        let result = link(&m, m.legacy_auth(), "kc", |url| {
            opened.lock().unwrap().push(url.to_string());
            come_back(&return_to, "link_code=one-time");
            Ok(())
        })
        .await;
        assert_eq!(result, Ok(()));
        assert_eq!(*opened.lock().unwrap(), vec![IDP.to_string()]);
    }

    /// The access token expired while the browser was open: the last step is
    /// repeated once with a refreshed token of the same session.
    #[tokio::test]
    async fn an_expired_token_is_refreshed_for_the_last_step() {
        for renewed_is_accepted in [true, false] {
            let server = server_of(ALICE).await;
            let return_to = mount_start(&server, IDP).await;
            Mock::given(method("POST"))
                .and(path("/auth/refresh"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "at-2", "refresh_token": "rt-2",
                    "expires_in": 900, "token_type": "Bearer", "setup_required": false
                })))
                .expect(1)
                .mount(&server)
                .await;
            if renewed_is_accepted {
                Mock::given(method("POST"))
                    .and(path(FINISH))
                    .and(header("authorization", "Bearer at-2"))
                    .respond_with(ResponseTemplate::new(204))
                    .mount(&server)
                    .await;
            }
            mount_finish(
                &server,
                ResponseTemplate::new(401).set_body_json(json!({ "error": "TOKEN_EXPIRED" })),
            )
            .await;
            let m = manager();
            sign_in(&m, &server, "at-1").await;
            let result = link(&m, m.legacy_auth(), "kc", |_| {
                come_back(&return_to, "link_code=one-time");
                Ok(())
            })
            .await;
            let want = if renewed_is_accepted {
                Ok(())
            } else {
                Err("TOKEN_EXPIRED".to_string())
            };
            assert_eq!(result, want);
            assert_eq!(
                link_requests(&server).await,
                [(AUTHORIZE, "at-1"), (FINISH, "at-1"), (FINISH, "at-2")]
                    .map(|(p, t)| (p.to_string(), format!("Bearer {t}")))
            );
        }
    }

    #[tokio::test]
    async fn a_refusal_is_the_servers_code() {
        let server = server_of(ALICE).await;
        let return_to = mount_start(&server, IDP).await;
        mount_finish(
            &server,
            ResponseTemplate::new(409)
                .set_body_json(json!({ "error": "IDENTITY_ALREADY_LINKED", "message": "x" })),
        )
        .await;
        let m = manager();
        sign_in(&m, &server, "at-1").await;
        for (query, code) in [
            ("link_code=one-time", "IDENTITY_ALREADY_LINKED"),
            ("link_error=ACCOUNT_BANNED", "ACCOUNT_BANNED"),
        ] {
            let result = link(&m, m.legacy_auth(), "kc", |_| {
                come_back(&return_to, query);
                Ok(())
            })
            .await;
            assert_eq!(result, Err(code.to_string()));
        }
    }

    /// Another server or another account, signed in while the browser was
    /// open: the link ends and the new session's token goes nowhere.
    #[tokio::test]
    async fn a_changed_session_drops_the_link_and_sends_nothing() {
        for (user, same_server) in [(ALICE, false), (BOB, false), (ALICE, true)] {
            let old = server_of(ALICE).await;
            mount_start(&old, IDP).await;
            mount_finish(&old, ResponseTemplate::new(204)).await;
            let other = server_of(user).await;
            mount_finish(&other, ResponseTemplate::new(204)).await;
            let m = manager();
            sign_in(&m, &old, "at-old").await;
            let next = if same_server { &old } else { &other };
            let (opened, seen) = tokio::sync::oneshot::channel();
            let opened = Mutex::new(Some(opened));
            let (result, ()) = tokio::join!(
                link(&m, m.legacy_auth(), "kc", |_| {
                    opened.lock().unwrap().take().unwrap().send(()).unwrap();
                    Ok(())
                }),
                async {
                    seen.await.unwrap();
                    sign_in(&m, next, "at-new").await;
                }
            );
            assert_eq!(result, Err(LINK_INVALID.to_string()));
            assert_eq!(
                link_requests(&old).await,
                vec![(AUTHORIZE.to_string(), "Bearer at-old".to_string())]
            );
            assert_eq!(link_requests(&other).await, vec![]);
        }
    }

    #[tokio::test]
    async fn signing_out_drops_the_open_link() {
        let server = server_of(ALICE).await;
        mount_start(&server, IDP).await;
        mount_finish(&server, ResponseTemplate::new(204)).await;
        let m = manager();
        sign_in(&m, &server, "at-1").await;
        let (opened, seen) = tokio::sync::oneshot::channel();
        let opened = Mutex::new(Some(opened));
        let (result, ()) = tokio::join!(
            link(&m, m.legacy_auth(), "kc", |_| {
                opened.lock().unwrap().take().unwrap().send(()).unwrap();
                Ok(())
            }),
            async {
                seen.await.unwrap();
                m.logout().await.unwrap();
            }
        );
        assert_eq!(result, Err(LINK_INVALID.to_string()));
        assert_eq!(link_requests(&server).await.len(), 1, "only the start");
        assert_eq!(
            link(&m, m.legacy_auth(), "kc", |_| Ok(())).await,
            Err(NOT_SIGNED_IN.to_string())
        );
    }

    /// The comparison itself: server, account and session must all match; a
    /// renewed access token is still the same session.
    #[tokio::test]
    async fn only_the_same_session_is_the_same() {
        let session = |server: &str, user: &str, generation: u64, token: &str| LinkSession {
            server_url: server.to_string(),
            access_token: token.to_string(),
            user_id: user.to_string(),
            generation,
        };
        let start = session("https://a.example", ALICE, 1, "at-1");
        assert!(start.is_same(&session("https://a.example", ALICE, 1, "at-2")));
        assert!(!start.is_same(&session("https://b.example", ALICE, 1, "at-1")));
        assert!(!start.is_same(&session("https://a.example", BOB, 1, "at-1")));
        assert!(!start.is_same(&session("https://a.example", ALICE, 2, "at-1")));
    }

    #[tokio::test]
    async fn only_a_safe_provider_address_is_opened() {
        for unsafe_url in [
            "http://idp.example.com/auth",
            "file:///etc/passwd",
            "https://user:pw@idp.example.com/auth",
        ] {
            let server = server_of(ALICE).await;
            mount_start(&server, unsafe_url).await;
            let m = manager();
            sign_in(&m, &server, "at-1").await;
            let result = link(&m, m.legacy_auth(), "kc", |url| -> Result<(), String> {
                panic!("opened {url}")
            })
            .await;
            assert_eq!(result, Err(FAILED.to_string()), "{unsafe_url}");
        }
    }

    #[tokio::test]
    async fn a_refused_start_is_the_servers_code() {
        let server = server_of(ALICE).await;
        Mock::given(method("GET"))
            .and(path(AUTHORIZE))
            .respond_with(
                ResponseTemplate::new(403).set_body_json(json!({ "error": "STEP_UP_REQUIRED" })),
            )
            .mount(&server)
            .await;
        let m = manager();
        sign_in(&m, &server, "at-1").await;
        let result: Result<(), String> = link(&m, m.legacy_auth(), "kc", |_| Ok(())).await;
        assert_eq!(result, Err("STEP_UP_REQUIRED".to_string()));
    }
}
