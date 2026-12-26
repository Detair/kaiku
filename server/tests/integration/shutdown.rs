//! Stopping the server binary (`vc_server::shutdown`): `docker stop` sends
//! SIGTERM and kills after ten seconds.
#![cfg(unix)]

use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use fred::interfaces::{KeysInterface, ListInterface};
use sqlx::PgPool;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;
use vc_server::config::Config;
use vc_server::shutdown::DRAIN;
use vc_server::webhooks::delivery::spawn_delivery_worker;

/// What `docker stop` grants before it kills.
const DOCKER_STOP_GRACE: Duration = Duration::from_secs(10);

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
        // A database of its own: the server sweeps presence data that other
        // tests share.
        let mut redis_url = url::Url::parse(&config.redis_url).unwrap();
        redis_url.set_path("/9");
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
}

#[sqlx::test]
async fn sigterm_ends_the_server_cleanly(pool: PgPool) {
    let mut server = Server::start(&pool).await;
    assert!(server.stop("-TERM").await.success());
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
    assert!(asked.elapsed() >= DRAIN, "the request was not running");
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
