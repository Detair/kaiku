//! Stopping the server binary (`vc_server::shutdown`): `docker stop` sends
//! SIGTERM and kills after ten seconds.
#![cfg(unix)]

use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use fred::interfaces::{ClientLike, KeysInterface, ListInterface};
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
use vc_server::config::Config;
use vc_server::permissions::GuildPermissions;
use vc_server::shutdown::{DRAIN, REQUEST_CANCEL_LEAD};
use vc_server::webhooks::delivery::spawn_delivery_worker;

use super::helpers::{
    add_guild_member, create_guild_with_default_role, create_test_user, create_voice_channel,
    generate_access_token, WsClient,
};

/// What `docker stop` grants before it kills.
const DOCKER_STOP_GRACE: Duration = Duration::from_secs(10);

/// Valkey database of the spawned servers. One of their own: they sweep
/// presence data and clear screen-share counters that other tests share.
const SERVER_VALKEY_DB: &str = "/9";

/// The server binary on the test database; killed when the test ends early.
struct Server {
    child: Child,
    addr: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    /// Start the binary and wait until it answers.
    async fn start(pool: &PgPool) -> Self {
        Self::start_with(pool, &[]).await
    }

    async fn start_with(pool: &PgPool, env: &[(&str, &str)]) -> Self {
        // Another test may take the free port before the server does.
        for _ in 0..3 {
            let mut server = Self::spawn(pool, env).await;
            if server.is_up().await {
                return server;
            }
        }
        panic!("the server ended at the start, three times");
    }

    /// Start the binary, without waiting for it.
    async fn spawn(pool: &PgPool, env: &[(&str, &str)]) -> Self {
        let config = Config::default_for_test();
        let database: String = sqlx::query_scalar("SELECT current_database()::text")
            .fetch_one(pool)
            .await
            .unwrap();
        let mut database_url = url::Url::parse(&config.database_url).unwrap();
        database_url.set_path(&database);
        let redis_url = server_redis_url(&config);
        // A port that was free a moment ago.
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap()
            .to_string();

        let child = Command::new(env!("CARGO_BIN_EXE_vc-server"))
            .env_clear()
            // No `.env` of the checkout above this directory.
            .current_dir(std::env::temp_dir())
            .env("BIND_ADDRESS", &addr)
            .env("DATABASE_URL", database_url.as_str())
            .env("REDIS_URL", redis_url.as_str())
            .env("RATE_LIMIT_ENABLED", "false")
            .env("JWT_PRIVATE_KEY", &config.jwt_private_key)
            .env("JWT_PUBLIC_KEY", &config.jwt_public_key)
            .env("PUBLIC_URL", "http://localhost:5173")
            .envs(env.iter().copied())
            .stdout(Stdio::null())
            .spawn()
            .expect("start vc-server");
        Self { child, addr }
    }

    /// Wait until the server answers; `false` when it ended instead.
    async fn is_up(&mut self) -> bool {
        let health = format!("http://{}/health", self.addr);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !http
            .get(&health)
            .send()
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            assert!(Instant::now() < deadline, "the server did not come up");
            if self.child.try_wait().unwrap().is_some() {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        true
    }

    /// Send `signal` and wait for the end, at most as long as `docker stop`.
    async fn stop(&mut self, signal: &str) -> ExitStatus {
        let pid = self.child.id().to_string();
        let sent = Command::new("kill").args([signal, &pid]).status().unwrap();
        assert!(sent.success());
        let started = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                started.elapsed() < DOCKER_STOP_GRACE,
                "still running {DOCKER_STOP_GRACE:?} after {signal}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// An authenticated web socket of the holder of `token`.
    async fn ws(&self, token: &str) -> WsClient {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{}/ws", self.addr))
            .await
            .expect("WebSocket connect");
        let auth = json!({ "type": "authenticate", "token": token }).to_string();
        ws.send(Message::Text(auth.into()))
            .await
            .expect("auth frame");
        next_of(&mut ws, "ready").await;
        ws
    }
}

fn server_redis_url(config: &Config) -> url::Url {
    let mut url = url::Url::parse(&config.redis_url).unwrap();
    url.set_path(SERVER_VALKEY_DB);
    url
}

async fn next_of(ws: &mut WsClient, event_type: &str) -> Value {
    let wait = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    let value: Value = serde_json::from_str(&text).expect("JSON");
                    if value["type"] == event_type {
                        return value;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended waiting for {event_type}: {other:?}"),
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(15), wait)
        .await
        .unwrap_or_else(|_| panic!("no {event_type}"))
}

/// Read until the Close frame; returns the event types seen and the close
/// code.
async fn read_until_close(ws: &mut WsClient) -> (Vec<Value>, Option<CloseCode>) {
    let mut events = Vec::new();
    let wait = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    events.push(serde_json::from_str(&text).expect("JSON"));
                }
                Some(Ok(Message::Close(frame))) => return frame.map(|f| f.code),
                Some(Ok(_)) => {}
                Some(Err(e)) => panic!("socket error before close: {e}"),
                None => return None,
            }
        }
    };
    let code = tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .expect("no close frame");
    (events, code)
}

#[sqlx::test]
async fn sigterm_ends_the_server_cleanly(pool: PgPool) {
    let mut server = Server::start(&pool).await;
    let asked = Instant::now();
    assert!(server.stop("-TERM").await.success());
    assert!(asked.elapsed() < DRAIN, "took {:?}", asked.elapsed());
}

#[sqlx::test]
async fn ctrl_c_ends_the_server_cleanly(pool: PgPool) {
    let mut server = Server::start(&pool).await;
    assert!(server.stop("-INT").await.success());
}

#[sqlx::test]
async fn a_request_that_never_ends_does_not_hold_the_server(pool: PgPool) {
    let mut server = Server::start(&pool).await;
    // The announced body never arrives.
    let mut stuck = TcpStream::connect(&server.addr).await.unwrap();
    stuck
        .write_all(
            b"POST /auth/login HTTP/1.1\r\nHost: localhost\r\n\
              Content-Type: application/json\r\nContent-Length: 100\r\n\r\n{",
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let asked = Instant::now();
    assert!(server.stop("-TERM").await.success());
    assert!(
        asked.elapsed() >= DRAIN - REQUEST_CANCEL_LEAD,
        "the request was not running"
    );
}

#[sqlx::test]
async fn sigterm_during_the_start_ends_the_server(pool: PgPool) {
    // The start waits for this mail server, which never answers.
    let mail = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = mail.local_addr().unwrap().port().to_string();
    let mut server = Server::spawn(
        &pool,
        &[
            ("SMTP_HOST", "127.0.0.1"),
            ("SMTP_PORT", &port),
            ("SMTP_USERNAME", "test"),
            ("SMTP_PASSWORD", "test"),
            ("SMTP_FROM", "kaiku@example.com"),
            ("SMTP_TLS", "none"),
        ],
    )
    .await;
    let _connection = tokio::time::timeout(Duration::from_secs(30), mail.accept())
        .await
        .expect("the server asks the mail server")
        .unwrap();
    assert!(server.stop("-TERM").await.success());
}

#[sqlx::test]
async fn a_silent_telemetry_collector_does_not_hold_the_server(pool: PgPool) {
    // Takes connections and never answers.
    let collector = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", collector.local_addr().unwrap());
    let mut server = Server::start_with(
        &pool,
        &[
            ("OBSERVABILITY_ENABLED", "true"),
            ("OTEL_EXPORTER_OTLP_ENDPOINT", &endpoint),
        ],
    )
    .await;
    assert!(server.stop("-TERM").await.success());
    let samples: i64 = sqlx::query_scalar("SELECT count(*) FROM telemetry_metric_samples")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(samples > 0, "the last metrics reach the database");
    tokio::time::timeout(Duration::from_secs(1), collector.accept())
        .await
        .expect("the server asked the collector")
        .unwrap();
}

#[sqlx::test]
async fn the_webhook_worker_leaves_new_deliveries_for_the_next_start(pool: PgPool) {
    const QUEUE: &str = "webhook:delivery:queue";
    // A database of its own: no other worker takes the entry.
    let mut redis_url = url::Url::parse(&Config::default_for_test().redis_url).unwrap();
    redis_url.set_path("/10");
    let redis = vc_server::db::create_redis_client(redis_url.as_str())
        .await
        .unwrap();
    let _: () = redis.del(QUEUE).await.unwrap();

    let stop = CancellationToken::new();
    let worker = tokio::spawn(spawn_delivery_worker(
        pool,
        redis.clone(),
        reqwest::Client::new(),
        None,
        stop.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    stop.cancel();
    tokio::time::timeout(DRAIN, worker)
        .await
        .expect("the worker ends in time")
        .unwrap();

    let _: () = redis.lpush(QUEUE, "later").await.unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;
    let waiting: i64 = redis.llen(QUEUE).await.unwrap();
    let _: () = redis.del(QUEUE).await.unwrap();
    assert_eq!(waiting, 1);
}

/// Open, authenticated sockets in a voice room: on SIGTERM every socket gets
/// Close 1012 at once (telling the sockets is the first thing the shutdown
/// does), both leave the room through the normal path (sessions finalized),
/// and the process ends in time. Whether a socket still hears
/// `voice_user_left` for the other before its own close frame is not
/// promised: the clients reconnect and rejoin (C32).
#[sqlx::test]
async fn sigterm_closes_sockets_with_1012_and_ends_voice_sessions(pool: PgPool) {
    let config = Config::default_for_test();
    let (owner, _) = create_test_user(&pool).await;
    let (member, _) = create_test_user(&pool).await;
    let guild = create_guild_with_default_role(
        &pool,
        owner,
        GuildPermissions::VIEW_CHANNEL | GuildPermissions::VOICE_CONNECT,
    )
    .await;
    add_guild_member(&pool, guild, member).await;
    let voice = create_voice_channel(&pool, guild, "voice").await;

    let mut server = Server::start(&pool).await;
    let mut sockets = Vec::new();
    for user in [owner, member] {
        let mut ws = server.ws(&generate_access_token(&config, user)).await;
        ws.send(Message::Text(
            json!({ "type": "voice_join", "channel_id": voice })
                .to_string()
                .into(),
        ))
        .await
        .expect("voice_join");
        next_of(&mut ws, "voice_room_state").await;
        sockets.push(ws);
    }

    let asked = Instant::now();
    let sockets_told = async {
        let mut left = 0;
        for ws in &mut sockets {
            let (events, code) = read_until_close(ws).await;
            assert_eq!(
                code,
                Some(CloseCode::Restart),
                "close code (events {events:?})"
            );
            left += events
                .iter()
                .filter(|e| e["type"] == "voice_user_left")
                .count();
        }
        assert!(left <= 1, "voice_user_left seen {left} times");
        asked.elapsed()
    };
    let (status, told_after) = tokio::join!(server.stop("-TERM"), sockets_told);
    assert!(status.success());
    assert!(
        told_after < Duration::from_secs(2),
        "close frames took {told_after:?}"
    );
    assert!(asked.elapsed() < DRAIN, "took {:?}", asked.elapsed());
    // Both left through the normal leave path (session finalized).
    let finalized: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM connection_sessions WHERE channel_id = $1 AND user_id = ANY($2)",
    )
    .bind(voice)
    .bind([owner, member])
    .fetch_one(&pool)
    .await
    .expect("count sessions");
    assert_eq!(finalized, 2);
}

/// The production startup clears screen-share slot counters left by a
/// previous process (single node: rooms start empty).
#[sqlx::test]
async fn startup_clears_stale_screen_share_counters(pool: PgPool) {
    let redis_url = server_redis_url(&Config::default_for_test());
    let redis = vc_server::db::create_redis_client(redis_url.as_str())
        .await
        .expect("connect test Valkey");
    let stale = format!(
        "{}{}",
        vc_server::voice::screen_share::SCREEN_SHARE_KEY_PREFIX,
        Uuid::new_v4()
    );
    let _: () = redis
        .set(&stale, 2, None, None, false)
        .await
        .expect("seed counter");

    let _server = Server::start(&pool).await;
    let exists: i64 = redis.exists(&stale).await.expect("exists");
    redis.quit().await.expect("quit");
    assert_eq!(exists, 0, "stale screen-share counter survived startup");
}
