//! Stopping the server binary (`vc_server::shutdown`): `docker stop` sends
//! SIGTERM and kills after ten seconds.
#![cfg(unix)]

use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use sqlx::PgPool;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use vc_server::config::Config;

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
        let config = Config::default_for_test();
        let database: String = sqlx::query_scalar("SELECT current_database()::text")
            .fetch_one(pool)
            .await
            .unwrap();
        let mut database_url = url::Url::parse(&config.database_url).unwrap();
        database_url.set_path(&database);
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
            .env("REDIS_URL", &config.redis_url)
            .env("JWT_PRIVATE_KEY", &config.jwt_private_key)
            .env("JWT_PUBLIC_KEY", &config.jwt_public_key)
            .env("PUBLIC_URL", "http://localhost:5173")
            .stdout(Stdio::null())
            .spawn()
            .expect("start vc-server");
        let mut server = Self { child, addr };

        let health = format!("http://{}/health", server.addr);
        let deadline = Instant::now() + Duration::from_secs(30);
        while !reqwest::get(&health)
            .await
            .is_ok_and(|r| r.status().is_success())
        {
            assert!(Instant::now() < deadline, "the server did not come up");
            if let Some(status) = server.child.try_wait().unwrap() {
                panic!("the server ended at the start: {status}");
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        server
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
    assert!(server.stop("-TERM").await.success());
}
