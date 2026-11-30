//! `kaiku-admin` recovery commands (F6 item 4; L1b Task 28).
//!
//! Run with: `cargo test --test integration cli_recovery`

use sqlx::PgPool;
use uuid::Uuid;
use vc_server::cli::{run, CliCtx, CliIo, Command};

use super::account_requests::{admin_with_device, bootstrap_user, start_bootstrap};
use super::helpers::approvals::KeyDeviceFixture;
use super::helpers::{create_test_user, make_admin, TestApp};

#[derive(Default)]
struct Out(Vec<String>);

impl CliIo for Out {
    fn print(&mut self, s: &str) {
        self.0.push(s.to_string());
    }

    async fn read_line(&mut self, _prompt: &str) -> std::io::Result<String> {
        Err(std::io::ErrorKind::UnexpectedEof.into())
    }
}

fn cli_ctx(app: &TestApp) -> CliCtx {
    CliCtx {
        db: app.pool.clone(),
        redis: app.state.redis.clone(),
        config: (*app.config).clone(),
    }
}

pub(super) async fn cli(app: &TestApp, args: &[&str]) -> anyhow::Result<Vec<String>> {
    let args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let cmd = Command::parse(&args).map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut out = Out::default();
    run(&cli_ctx(app), cmd, &mut out).await?;
    Ok(out.0)
}

async fn audit_actions(pool: &PgPool, user: Uuid) -> Vec<String> {
    sqlx::query_scalar(
        "SELECT action FROM system_audit_log WHERE target_id = $1 AND action LIKE 'cli.%'
          ORDER BY created_at",
    )
    .bind(user)
    .fetch_all(pool)
    .await
    .unwrap()
}

#[sqlx::test]
async fn cli_resets_throttles_and_compromised_factors(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name) = create_test_user(&pool).await;
    sqlx::query(
        "UPDATE users SET password_hash = 'x', mfa_secret = 'y', password_state = 'compromised',
                totp_state = 'throttled'
          WHERE id = $1",
    )
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    cli(&app, &["factor", "reset", &name, "password"])
        .await
        .unwrap();
    cli(&app, &["throttle", "reset", &name]).await.unwrap();
    let (pw, totp): (String, String) =
        sqlx::query_as("SELECT password_state, totp_state FROM users WHERE id = $1")
            .bind(user)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((pw.as_str(), totp.as_str()), ("active", "active"));
    assert_eq!(
        audit_actions(&pool, user).await,
        ["cli.factor.reset", "cli.throttle.reset"]
    );
}

#[sqlx::test]
async fn cli_does_immediate_actions_on_admin_accounts(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (admin, name) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let dev = KeyDeviceFixture::insert(&pool, &app.config, admin, "active").await;
    let (contact, contact_name) = create_test_user(&pool).await;
    cli(&app, &["may-approve", &name, "off"]).await.unwrap();
    cli(&app, &["recovery-contact", &name, &contact_name])
        .await
        .unwrap();
    cli(&app, &["sessions", "end", &name, "--all"])
        .await
        .unwrap();
    cli(&app, &["devices", "remove", &name, &dev.row_id.to_string()])
        .await
        .unwrap();
    cli(&app, &["admin", "demote", &name]).await.unwrap();
    let (may, rc, is_admin): (bool, Option<Uuid>, bool) = sqlx::query_as(
        "SELECT may_approve, recovery_contact_id,
                EXISTS (SELECT 1 FROM system_admins WHERE user_id = u.id)
           FROM users u WHERE id = $1",
    )
    .bind(admin)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!may);
    assert_eq!(rc, Some(contact));
    assert!(!is_admin);
    let events: Vec<String> = sqlx::query_scalar(
        "SELECT event_type FROM security_events WHERE subject_id = $1 AND actor_kind = 'cli'
          ORDER BY created_at",
    )
    .bind(admin)
    .fetch_all(&pool)
    .await
    .unwrap();
    for t in [
        "recovery_contact_named",
        "sessions_ended",
        "authenticator_removed",
        "admin_role_removed",
    ] {
        assert!(events.contains(&t.to_string()), "{t}: {events:?}");
    }
}

#[sqlx::test]
async fn cli_cancels_a_request(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    admin_with_device(&app).await;
    let (user, name, totp) = bootstrap_user(&app).await;
    let (s, b) = start_bootstrap(&app, user, &name, &totp).await;
    assert_eq!(s, 201, "{b}");
    let id = b["request"]["id"].as_str().unwrap().to_string();
    cli(&app, &["request", "cancel", &id]).await.unwrap();
    let (state, by): (String, serde_json::Value) =
        sqlx::query_as("SELECT state, cancelled_by FROM account_requests WHERE id = $1::uuid")
            .bind(&id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(state, "cancelled");
    assert_eq!(by["kind"], "cli");
    // A second cancel fails (the request is no longer open).
    let err = cli(&app, &["request", "cancel", &id]).await.unwrap_err();
    assert!(err.to_string().to_lowercase().contains("cancel"), "{err}");
}

#[sqlx::test]
async fn every_cli_action_is_audited_and_notified(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let (other_admin, _) = create_test_user(&pool).await;
    make_admin(&pool, other_admin).await;
    let (user, name) = create_test_user(&pool).await;
    let (_, contact_name) = create_test_user(&pool).await;
    sqlx::query(
        "UPDATE users SET password_hash = 'x', mfa_secret = 'y', password_state = 'compromised',
                totp_state = 'throttled' WHERE id = $1",
    )
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    let dev = KeyDeviceFixture::insert(&pool, &app.config, user, "active").await;
    cli(&app, &["recovery-contact", &name, &contact_name])
        .await
        .unwrap();
    cli(&app, &["factor", "reset", &name, "password"])
        .await
        .unwrap();
    cli(&app, &["throttle", "reset", &name]).await.unwrap();
    cli(&app, &["may-approve", &name, "off"]).await.unwrap();
    cli(&app, &["sessions", "end", &name, "--all"])
        .await
        .unwrap();
    cli(&app, &["devices", "remove", &name, &dev.row_id.to_string()])
        .await
        .unwrap();
    cli(&app, &["recovery-contact", &name, "--none"])
        .await
        .unwrap();
    assert_eq!(
        audit_actions(&pool, user).await,
        [
            "cli.recovery_contact",
            "cli.factor.reset",
            "cli.throttle.reset",
            "cli.may_approve",
            "cli.sessions.end",
            "cli.devices.remove",
            "cli.recovery_contact"
        ]
    );
    let events: Vec<(String, serde_json::Value)> = sqlx::query_as(
        "SELECT event_type, details FROM security_events
          WHERE subject_id = $1 AND actor_kind = 'cli' ORDER BY created_at, id",
    )
    .bind(user)
    .fetch_all(&pool)
    .await
    .unwrap();
    let types: Vec<&str> = events.iter().map(|(t, _)| t.as_str()).collect();
    for t in [
        "recovery_contact_named",
        "factor_restored",
        "throttle_reset",
        "may_approve_changed",
        "sessions_ended",
        "authenticator_removed",
        "recovery_contact_changed",
    ] {
        assert!(types.contains(&t), "{t}: {types:?}");
    }
    let restored = &events
        .iter()
        .find(|(t, _)| t == "factor_restored")
        .unwrap()
        .1;
    assert_eq!(
        *restored,
        serde_json::json!({"factor": "password", "by": "cli"})
    );
    let may = &events
        .iter()
        .find(|(t, _)| t == "may_approve_changed")
        .unwrap()
        .1;
    assert_eq!(*may, serde_json::json!({"may_approve": false, "by": "cli"}));
    // High events reach every admin (the sweep delivers what is pending).
    vc_server::security_events::notices::deliver_pending(&app.state)
        .await
        .unwrap();
    for t in ["factor_restored", "may_approve_changed", "sessions_ended"] {
        let n: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM security_notices
              WHERE subject_id = $1 AND recipient_id = $2 AND event_type = $3",
        )
        .bind(user)
        .bind(other_admin)
        .bind(t)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(n, 1, "{t} to the other admin");
    }
}

/// Codex r2 M11: a throttle reset that only clears a Valkey delay is an
/// event too.
#[sqlx::test]
async fn a_delay_only_reset_is_recorded(pool: PgPool) {
    use fred::interfaces::HashesInterface;
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name) = create_test_user(&pool).await;
    let _: () = app
        .state
        .redis
        .hset(
            vc_server::ratelimit::account::CounterKey::totp(user, 1).redis_key(),
            ("count", 7),
        )
        .await
        .unwrap();
    cli(&app, &["throttle", "reset", &name]).await.unwrap();
    let details: Vec<serde_json::Value> = sqlx::query_scalar(
        "SELECT details FROM security_events WHERE subject_id = $1 AND event_type = 'throttle_reset'",
    )
    .bind(user)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        details,
        vec![serde_json::json!({"factor": "totp", "by": "cli"})]
    );
}

/// Fable r4 (b): a CLI reset starts a new epoch instead of deleting the
/// counter, so effects scheduled before it (epoch 0) never match again.
#[sqlx::test]
async fn a_cli_reset_starts_a_new_epoch(pool: PgPool) {
    use fred::interfaces::{HashesInterface, KeysInterface};
    use vc_server::ratelimit::account::{AccountLimiter, CounterKey};
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name) = create_test_user(&pool).await;
    let key = CounterKey::totp(user, 1);
    let _: () = app.state.redis.del(key.redis_key()).await.unwrap();
    let _: () = app
        .state
        .redis
        .hset(key.redis_key(), ("count", 99))
        .await
        .unwrap();
    cli(&app, &["throttle", "reset", &name]).await.unwrap();
    let (count, epoch) = AccountLimiter::new(&app.state.redis)
        .read(&key)
        .await
        .unwrap();
    assert_eq!((count, epoch), (0, 1), "a new epoch, not a fresh counter");
}

/// Fable r4 (c): a counter whose failures a success already cleared (count
/// 0, a later epoch, no delay) is no delay, so no `throttle_reset`.
#[sqlx::test]
async fn a_cleared_counter_is_no_reset_event(pool: PgPool) {
    use fred::interfaces::KeysInterface;
    use vc_server::ratelimit::account::{AccountLimiter, CounterKey};
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name) = create_test_user(&pool).await;
    let key = CounterKey::totp(user, 1);
    let _: () = app.state.redis.del(key.redis_key()).await.unwrap();
    let limiter = AccountLimiter::new(&app.state.redis);
    limiter.record_failure_epoch(&key).await.unwrap();
    limiter.reset_epoch(&key).await.unwrap();
    cli(&app, &["throttle", "reset", &name]).await.unwrap();
    let resets: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM security_events WHERE subject_id = $1 AND event_type = 'throttle_reset'",
    )
    .bind(user)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(resets, 0);
}

/// A reset whose counter store does not answer changes nothing and fails:
/// the factor stays blocked, the counters and their wait time stay, no
/// audit row or event is written, and the command says so.
#[sqlx::test]
async fn a_reset_without_the_store_changes_nothing(pool: PgPool) {
    use fred::interfaces::HashesInterface;
    use vc_server::ratelimit::account::CounterKey;
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name) = create_test_user(&pool).await;
    sqlx::query(
        "UPDATE users SET password_hash = 'x', mfa_secret = 'y', password_state = 'throttled',
                totp_state = 'throttled'
          WHERE id = $1",
    )
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    let next = chrono::Utc::now().timestamp() + 3600;
    let keys = [CounterKey::password(&name), CounterKey::totp(user, 1)];
    for key in &keys {
        let _: () = app
            .state
            .redis
            .hset(key.redis_key(), [("count", 7), ("next", next)])
            .await
            .unwrap();
    }
    let broken = CliCtx {
        db: app.pool.clone(),
        redis: super::helpers::login::failing_valkey(&app.config).await,
        config: (*app.config).clone(),
    };
    for args in [
        vec!["throttle", "reset", name.as_str()],
        vec!["factor", "reset", name.as_str(), "password"],
        vec!["factor", "reset", name.as_str(), "totp"],
    ] {
        let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
        let cmd = Command::parse(&owned).unwrap();
        let mut out = Out::default();
        let err = run(&broken, cmd, &mut out)
            .await
            .expect_err("a reset without the store must fail");
        // `throttle reset` stops at its first read; a factor reset fails at
        // its reset, which may have taken effect all the same.
        let expected = if args[0] == "throttle" {
            format!("The sign-in counter store did not answer, so nothing was changed for {name}.")
        } else {
            format!(
                "The sign-in counter store did not answer. Nothing was saved for {name}, but the \
                 counter may have been reset all the same. Run the command again."
            )
        };
        assert_eq!(err.to_string(), expected, "{args:?}");
        assert!(out.0.is_empty(), "{args:?}: {:?}", out.0);
    }
    let (pw, totp): (String, String) =
        sqlx::query_as("SELECT password_state, totp_state FROM users WHERE id = $1")
            .bind(user)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((pw.as_str(), totp.as_str()), ("throttled", "throttled"));
    for key in &keys {
        let (count, at): (Option<i64>, Option<i64>) = app
            .state
            .redis
            .hmget(key.redis_key(), vec!["count", "next"])
            .await
            .unwrap();
        assert_eq!((count, at), (Some(7), Some(next)), "{key:?}");
    }
    assert!(audit_actions(&pool, user).await.is_empty());
    let events: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM security_events WHERE subject_id = $1")
            .bind(user)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(events, 0);
}

/// Run `args` on a command-line context with the given Valkey client.
async fn cli_on(
    app: &TestApp,
    redis: fred::clients::Client,
    args: &[&str],
) -> (anyhow::Result<()>, Vec<String>) {
    let owned: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let cmd = Command::parse(&owned).unwrap();
    let ctx = CliCtx {
        db: app.pool.clone(),
        redis,
        config: (*app.config).clone(),
    };
    let mut out = Out::default();
    let result = run(&ctx, cmd, &mut out).await;
    (result, out.0)
}

/// `(count, next, epoch)` of a counter.
async fn counter_of(
    app: &TestApp,
    key: &vc_server::ratelimit::account::CounterKey,
) -> (Option<i64>, Option<i64>, Option<i64>) {
    use fred::interfaces::HashesInterface;
    app.state
        .redis
        .hmget(key.redis_key(), vec!["count", "next", "epoch"])
        .await
        .unwrap()
}

async fn delay_counter(app: &TestApp, key: &vc_server::ratelimit::account::CounterKey) -> i64 {
    use fred::interfaces::{HashesInterface, KeysInterface};
    let next = chrono::Utc::now().timestamp() + 3600;
    let _: () = app.state.redis.del(key.redis_key()).await.unwrap();
    let _: () = app
        .state
        .redis
        .hset(key.redis_key(), [("count", 7), ("next", next)])
        .await
        .unwrap();
    next
}

async fn event_count(pool: &PgPool, user: Uuid) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM security_events WHERE subject_id = $1")
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn states_of(pool: &PgPool, user: Uuid) -> (String, String) {
    sqlx::query_as("SELECT password_state, totp_state FROM users WHERE id = $1")
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn totp_generation(pool: &PgPool, user: Uuid) -> i64 {
    sqlx::query_scalar("SELECT totp_generation FROM users WHERE id = $1")
        .bind(user)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// A throttle reset that cannot read what there is to clear stops before
/// it changes anything and says so: the factors, the counters and the
/// events stay as they were.
#[sqlx::test]
async fn a_throttle_reset_that_cannot_read_the_counters_changes_nothing(pool: PgPool) {
    use vc_server::ratelimit::account::CounterKey;

    use super::helpers::login::restricted_valkey;
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name) = create_test_user(&pool).await;
    let key = CounterKey::password(&name);
    let next = delay_counter(&app, &key).await;
    let (redis, _acl) = restricted_valkey(&app.config, &["-hmget"]).await;
    let (result, out) = cli_on(&app, redis, &["throttle", "reset", &name]).await;
    let err = result.expect_err("a reset that cannot read the counters must fail");
    assert_eq!(
        err.to_string(),
        format!("The sign-in counter store did not answer, so nothing was changed for {name}.")
    );
    assert!(out.is_empty(), "{out:?}");
    let (pw, totp) = states_of(&pool, user).await;
    assert_eq!((pw.as_str(), totp.as_str()), ("active", "active"));
    assert_eq!(counter_of(&app, &key).await, (Some(7), Some(next), None));
    assert!(audit_actions(&pool, user).await.is_empty());
    assert_eq!(event_count(&pool, user).await, 0);
}

/// Make the next commit of a transaction that writes an audit row fail
/// (a deferred trigger); returns the statement that removes it again.
async fn refuse_audit_commits(pool: &PgPool) -> &'static str {
    sqlx::query(
        "CREATE FUNCTION test_refuse_commit() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN RAISE EXCEPTION 'commit refused for the test'; END $$",
    )
    .execute(pool)
    .await
    .unwrap();
    sqlx::query(
        "CREATE CONSTRAINT TRIGGER test_refuse_commit AFTER INSERT ON system_audit_log
           DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION test_refuse_commit()",
    )
    .execute(pool)
    .await
    .unwrap();
    "DROP TRIGGER test_refuse_commit ON system_audit_log"
}

/// When the database commit fails after the counter was reset, both
/// resets say that the counter was already reset and to run the command
/// again; the database's error stays
/// visible. Run again, the command completes.
#[sqlx::test]
async fn a_failed_commit_after_the_counter_reset_says_so(pool: PgPool) {
    use vc_server::ratelimit::account::CounterKey;
    let app = TestApp::with_pool(pool.clone()).await;
    for (args, counters) in [
        (
            ["factor", "reset", "", "password"].as_slice(),
            "the sign-in counter of {name} was already reset",
        ),
        (
            ["throttle", "reset", ""].as_slice(),
            "the sign-in counters of {name} were already reset",
        ),
    ] {
        let (user, name) = create_test_user(&pool).await;
        sqlx::query(
            "UPDATE users SET password_hash = 'x', password_state = 'throttled' WHERE id = $1",
        )
        .bind(user)
        .execute(&pool)
        .await
        .unwrap();
        let key = CounterKey::password(&name);
        delay_counter(&app, &key).await;
        let args: Vec<&str> = args
            .iter()
            .map(|a| if a.is_empty() { name.as_str() } else { a })
            .collect();
        let drop_trigger = refuse_audit_commits(&pool).await;
        let (result, out) = cli_on(&app, app.state.redis.clone(), &args).await;
        let err = result.expect_err("the commit was refused");
        let shown = format!("{err:#}");
        let sentence = format!(
            "The database did not confirm the reset, but {}. Run the command again.",
            counters.replace("{name}", &name)
        );
        assert!(shown.starts_with(&sentence), "{args:?}: {shown}");
        assert!(
            shown.contains("commit refused for the test"),
            "{args:?}: {shown}"
        );
        assert!(out.is_empty(), "{args:?}: {out:?}");
        assert_eq!(states_of(&pool, user).await.0, "throttled", "{args:?}");
        assert_eq!(
            counter_of(&app, &key).await,
            (Some(0), None, Some(1)),
            "{args:?}: the counter was reset"
        );
        assert_eq!(event_count(&pool, user).await, 0, "{args:?}");
        sqlx::query(drop_trigger).execute(&pool).await.unwrap();
        sqlx::query("DROP FUNCTION test_refuse_commit()")
            .execute(&pool)
            .await
            .unwrap();
        let (result, _) = cli_on(&app, app.state.redis.clone(), &args).await;
        result.unwrap();
        assert_eq!(states_of(&pool, user).await.0, "active", "{args:?}");
        assert_eq!(event_count(&pool, user).await, 1, "{args:?}");
    }
}

/// When the store fails at the sign-in code's counter after the password
/// counter was reset, the throttle reset says that the password counter
/// was already reset, that the code's counter may have been reset too,
/// that nothing else was saved and to run the command again.
#[sqlx::test]
async fn a_throttle_reset_that_fails_at_the_second_counter_says_so(pool: PgPool) {
    use vc_server::ratelimit::account::CounterKey;

    use super::helpers::login::restricted_valkey;
    let app = TestApp::with_pool(pool.clone()).await;
    let (user, name) = create_test_user(&pool).await;
    sqlx::query(
        "UPDATE users SET password_hash = 'x', mfa_secret = 'y', password_state = 'throttled',
                totp_state = 'throttled'
          WHERE id = $1",
    )
    .bind(user)
    .execute(&pool)
    .await
    .unwrap();
    let password = CounterKey::password(&name);
    let totp = CounterKey::totp(user, totp_generation(&pool, user).await);
    delay_counter(&app, &password).await;
    let next = delay_counter(&app, &totp).await;
    // The password counter may be written; the code's counter only read.
    let (redis, _acl) = restricted_valkey(
        &app.config,
        &[
            "resetkeys",
            "~ratelimit:acct:password:*",
            "%R~ratelimit:acct:totp:*",
        ],
    )
    .await;
    let (result, out) = cli_on(&app, redis, &["throttle", "reset", &name]).await;
    let err = result.expect_err("the second reset was refused");
    assert_eq!(
        err.to_string(),
        format!(
            "The sign-in counter store did not answer. The password counter of {name} was \
             already reset and the code's counter may have been reset too; nothing else was \
             saved. Run the command again."
        )
    );
    assert!(out.is_empty(), "{out:?}");
    let (pw, code) = states_of(&pool, user).await;
    assert_eq!((pw.as_str(), code.as_str()), ("throttled", "throttled"));
    assert_eq!(counter_of(&app, &password).await, (Some(0), None, Some(1)));
    assert_eq!(counter_of(&app, &totp).await, (Some(7), Some(next), None));
    assert!(audit_actions(&pool, user).await.is_empty());
    assert_eq!(event_count(&pool, user).await, 0);
}
