//! Losing access takes effect on open connections: kick, leave, role and
//! override changes and channel deletion drop the affected WebSocket channel
//! subscriptions and remove the member from voice (`voice_removed`, C31).

use std::time::Duration;

use futures::SinkExt;
use serde_json::{json, Value};
use sqlx::PgPool;
use tokio_tungstenite::tungstenite::Message;
use uuid::Uuid;
use vc_server::config::Config;
use vc_server::permissions::GuildPermissions;
use vc_server::ws::ServerEvent;

use super::helpers::{
    add_guild_member, create_channel, create_elevated_session, create_guild_with_default_role,
    create_session_with_token, create_test_user, create_voice_channel, expect_no_ws_event,
    generate_access_token, grant_step_up, make_admin, next_ws_event, spawn_test_server, ws_connect,
    TestApp, TestServer, WsClient,
};

const EVENT_TIMEOUT: Duration = Duration::from_secs(15);
/// How long a test waits to be sure an event does NOT arrive.
const QUIET: Duration = Duration::from_secs(2);

fn member_perms() -> GuildPermissions {
    GuildPermissions::VIEW_CHANNEL
        | GuildPermissions::SEND_MESSAGES
        | GuildPermissions::VOICE_CONNECT
}

async fn everyone_role(pool: &PgPool, guild: Uuid) -> Uuid {
    sqlx::query_scalar("SELECT id FROM guild_roles WHERE guild_id = $1 AND is_default")
        .bind(guild)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn create_role(pool: &PgPool, guild: Uuid, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO guild_roles (id, guild_id, name, permissions, position) VALUES ($1, $2, $3, 0, 1)",
    )
    .bind(id)
    .bind(guild)
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn assign_role(pool: &PgPool, guild: Uuid, user: Uuid, role: Uuid) {
    sqlx::query("INSERT INTO guild_member_roles (guild_id, user_id, role_id) VALUES ($1, $2, $3)")
        .bind(guild)
        .bind(user)
        .bind(role)
        .execute(pool)
        .await
        .unwrap();
}

async fn set_override(
    pool: &PgPool,
    channel: Uuid,
    role: Uuid,
    allow: GuildPermissions,
    deny: GuildPermissions,
) {
    sqlx::query(
        "INSERT INTO channel_overrides (id, channel_id, role_id, allow_permissions, deny_permissions)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(Uuid::now_v7())
    .bind(channel)
    .bind(role)
    .bind(allow.to_db())
    .bind(deny.to_db())
    .execute(pool)
    .await
    .unwrap();
}

/// Owner, member and their server (`@everyone` may view, write and talk).
struct Fixture {
    app: TestApp,
    server: TestServer,
    owner: Uuid,
    member: Uuid,
    guild: Uuid,
    owner_token: String,
    member_token: String,
}

async fn fixture_with_config(pool: &PgPool, config: Config) -> Fixture {
    let app = TestApp::with_pool_and_config(pool.clone(), config).await;
    let server = spawn_test_server(app.router.clone()).await;
    let (owner, _) = create_test_user(pool).await;
    let (member, _) = create_test_user(pool).await;
    let guild = create_guild_with_default_role(pool, owner, member_perms()).await;
    add_guild_member(pool, guild, member).await;
    let owner_token = generate_access_token(&app.config, owner);
    let member_token = generate_access_token(&app.config, member);
    Fixture {
        app,
        server,
        owner,
        member,
        guild,
        owner_token,
        member_token,
    }
}

async fn fixture(pool: &PgPool) -> Fixture {
    fixture_with_config(pool, Config::default_for_test()).await
}

async fn send(ws: &mut WsClient, value: Value) {
    ws.send(Message::Text(value.to_string().into()))
        .await
        .expect("send ws frame");
}

async fn connect_ready(server: &TestServer, token: &str) -> WsClient {
    let mut ws = ws_connect(server, token).await;
    next_ws_event(&mut ws, "ready", EVENT_TIMEOUT).await;
    ws
}

async fn subscribe(ws: &mut WsClient, channel: Uuid) {
    send(ws, json!({ "type": "subscribe", "channel_id": channel })).await;
    let ack = next_ws_event(ws, "subscribed", EVENT_TIMEOUT).await;
    assert_eq!(ack["channel_id"], channel.to_string());
}

async fn post_message(fx: &Fixture, channel: Uuid, content: &str) {
    let resp = reqwest::Client::new()
        .post(format!("{}/api/messages/channel/{channel}", fx.server.url))
        .bearer_auth(&fx.owner_token)
        .json(&json!({ "content": content }))
        .send()
        .await
        .expect("POST message");
    assert!(
        resp.status().is_success(),
        "POST message: {}",
        resp.status()
    );
}

async fn owner_request(fx: &Fixture, method: reqwest::Method, path: &str, body: Option<Value>) {
    let mut req = reqwest::Client::new()
        .request(method.clone(), format!("{}{path}", fx.server.url))
        .bearer_auth(&fx.owner_token);
    if let Some(body) = body {
        req = req.json(&body);
    }
    let resp = req.send().await.expect("owner request");
    assert!(
        resp.status().is_success(),
        "{method} {path}: {}",
        resp.status()
    );
}

/// The member's socket gets the "before" message and not the "after" one.
async fn assert_message_cut_off(fx: &Fixture, ws: &mut WsClient, channel: Uuid) {
    post_message(fx, channel, "after").await;
    expect_no_ws_event(ws, "message_new", QUIET).await;
}

async fn assert_receives(fx: &Fixture, ws: &mut WsClient, channel: Uuid) {
    post_message(fx, channel, "before").await;
    let ev = next_ws_event(ws, "message_new", EVENT_TIMEOUT).await;
    assert_eq!(ev["message"]["content"], "before");
}

// ---------------------------------------------------------------------------
// A4: channel subscriptions
// ---------------------------------------------------------------------------

/// A private channel visible through a role: removing the role ends the
/// member's live feed of it at once.
#[sqlx::test]
async fn role_removal_stops_private_channel_messages(pool: PgPool) {
    let fx = fixture(&pool).await;
    let private = create_channel(&pool, fx.guild, "private").await;
    let everyone = everyone_role(&pool, fx.guild).await;
    let role = create_role(&pool, fx.guild, "insiders").await;
    set_override(
        &pool,
        private,
        everyone,
        GuildPermissions::empty(),
        GuildPermissions::VIEW_CHANNEL,
    )
    .await;
    set_override(
        &pool,
        private,
        role,
        GuildPermissions::VIEW_CHANNEL,
        GuildPermissions::empty(),
    )
    .await;
    assign_role(&pool, fx.guild, fx.member, role).await;

    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, private).await;
    assert_receives(&fx, &mut ws, private).await;

    owner_request(
        &fx,
        reqwest::Method::DELETE,
        &format!(
            "/api/guilds/{}/members/{}/roles/{role}",
            fx.guild, fx.member
        ),
        None,
    )
    .await;
    assert_message_cut_off(&fx, &mut ws, private).await;
}

#[sqlx::test]
async fn kick_stops_channel_messages(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    assert_receives(&fx, &mut ws, channel).await;

    owner_request(
        &fx,
        reqwest::Method::DELETE,
        &format!("/api/guilds/{}/members/{}", fx.guild, fx.member),
        None,
    )
    .await;
    assert_message_cut_off(&fx, &mut ws, channel).await;
}

#[sqlx::test]
async fn override_deny_stops_channel_messages(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let everyone = everyone_role(&pool, fx.guild).await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    assert_receives(&fx, &mut ws, channel).await;

    owner_request(
        &fx,
        reqwest::Method::PUT,
        &format!("/api/channels/{channel}/overrides/{everyone}"),
        Some(json!({ "allow": 0, "deny": GuildPermissions::VIEW_CHANNEL.bits() })),
    )
    .await;
    assert_message_cut_off(&fx, &mut ws, channel).await;
}

/// A change that published no notice (here: written straight to the
/// database) is caught by the periodic re-check.
#[sqlx::test]
async fn backstop_drops_subscription_without_notice(pool: PgPool) {
    let mut config = Config::default_for_test();
    config.session_recheck_secs = 1;
    let fx = fixture_with_config(&pool, config).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    assert_receives(&fx, &mut ws, channel).await;

    sqlx::query("DELETE FROM guild_members WHERE guild_id = $1 AND user_id = $2")
        .bind(fx.guild)
        .bind(fx.member)
        .execute(&pool)
        .await
        .unwrap();
    // Two re-check periods.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_message_cut_off(&fx, &mut ws, channel).await;
}

/// The admin event subscription is re-checked on the same tick: a socket
/// that is no longer an elevated admin stops getting admin events.
#[sqlx::test]
async fn admin_subscription_dropped_on_backstop(pool: PgPool) {
    let mut config = Config::default_for_test();
    config.session_recheck_secs = 1;
    let app = TestApp::with_pool_and_config(pool.clone(), config).await;
    let server = spawn_test_server(app.router.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let token = create_elevated_session(&pool, &app.config, admin).await;

    let mut ws = connect_ready(&server, &token).await;
    send(&mut ws, json!({ "type": "admin_subscribe" })).await;
    // The subscribe has no ack: the ping after it is answered once it ran.
    until_pong(&mut ws).await;
    assert!(admin_event_arrives(&app, &mut ws, admin).await);

    sqlx::query("DELETE FROM system_admins WHERE user_id = $1")
        .bind(admin)
        .execute(&pool)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(!admin_event_arrives(&app, &mut ws, admin).await);
}

/// Publish an admin event of this test (other tests share the admin
/// channel), then a marker on the user's own channel through the same
/// connection: the socket's forwarder handles them in that order. Returns
/// whether the admin event was written before the marker.
async fn admin_event_arrives(app: &TestApp, ws: &mut WsClient, user: Uuid) -> bool {
    use futures::StreamExt;
    let subject = Uuid::new_v4();
    let event = ServerEvent::AdminUserUnbanned {
        user_id: subject,
        username: "someone".into(),
    };
    vc_server::ws::broadcast_admin_event(&app.state.redis, &event)
        .await
        .expect("publish");
    let marker = Uuid::new_v4();
    vc_server::ws::broadcast_to_user(
        &app.state.redis,
        user,
        &ServerEvent::Unsubscribed { channel_id: marker },
    )
    .await
    .expect("publish marker");
    let mut arrived = false;
    let wait = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    let v: Value = serde_json::from_str(&text).unwrap();
                    if v["type"] == "admin_user_unbanned" && v["user_id"] == subject.to_string() {
                        arrived = true;
                    }
                    if v["type"] == "unsubscribed" && v["channel_id"] == marker.to_string() {
                        return;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended before the marker: {other:?}"),
            }
        }
    };
    tokio::time::timeout(EVENT_TIMEOUT, wait)
        .await
        .expect("no marker");
    arrived
}

// ---------------------------------------------------------------------------
// A5: voice
// ---------------------------------------------------------------------------

async fn join_voice(ws: &mut WsClient, channel: Uuid) {
    send(ws, json!({ "type": "voice_join", "channel_id": channel })).await;
    next_ws_event(ws, "voice_room_state", EVENT_TIMEOUT).await;
}

async fn in_room(fx: &Fixture, channel: Uuid, user: Uuid) -> bool {
    match fx.app.state.sfu.get_room(channel).await {
        Some(room) => room.get_peer(user).await.is_some(),
        None => false,
    }
}

#[sqlx::test]
async fn kicked_voice_member_is_removed_with_voice_removed(pool: PgPool) {
    let fx = fixture(&pool).await;
    let voice = create_voice_channel(&pool, fx.guild, "voice").await;
    let mut owner_ws = connect_ready(&fx.server, &fx.owner_token).await;
    let mut member_ws = connect_ready(&fx.server, &fx.member_token).await;
    join_voice(&mut owner_ws, voice).await;
    join_voice(&mut member_ws, voice).await;
    assert!(in_room(&fx, voice, fx.member).await);

    owner_request(
        &fx,
        reqwest::Method::DELETE,
        &format!("/api/guilds/{}/members/{}", fx.guild, fx.member),
        None,
    )
    .await;

    assert!(
        !in_room(&fx, voice, fx.member).await,
        "kicked member still in the room"
    );
    assert!(in_room(&fx, voice, fx.owner).await, "owner was removed too");
    let removed = next_ws_event(&mut member_ws, "voice_removed", EVENT_TIMEOUT).await;
    assert_eq!(
        removed,
        json!({ "type": "voice_removed", "channel_id": voice, "reason": "kicked" })
    );
    let left = next_ws_event(&mut owner_ws, "voice_user_left", EVENT_TIMEOUT).await;
    assert_eq!(left["user_id"], fx.member.to_string());
}

/// A kick whose request is abandoned while the kicked member is being
/// removed from voice still completes the removal: the others are told,
/// the member's connections are closed and the member's share slot is free
/// again.
#[sqlx::test]
async fn abandoned_kick_still_completes_the_voice_removal(pool: PgPool) {
    use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;

    let app =
        TestApp::with_config_and_screen_share_limiter(pool.clone(), Config::default_for_test())
            .await;
    let server = spawn_test_server(app.router.clone()).await;
    let (owner, _) = create_test_user(&pool).await;
    let (member, _) = create_test_user(&pool).await;
    let guild = create_guild_with_default_role(
        &pool,
        owner,
        member_perms() | GuildPermissions::SCREEN_SHARE,
    )
    .await;
    add_guild_member(&pool, guild, member).await;
    let voice = create_voice_channel(&pool, guild, "voice").await;
    sqlx::query("UPDATE channels SET max_screen_shares = 1 WHERE id = $1")
        .bind(voice)
        .execute(&pool)
        .await
        .unwrap();
    let owner_token = generate_access_token(&app.config, owner);
    let member_token = generate_access_token(&app.config, member);
    // Only the kick's own removal may remove the member here.
    vc_server::ws::test_hooks::disable_access_wake(member);
    let mut owner_ws = connect_ready(&server, &owner_token).await;
    let mut member_ws = connect_ready(&server, &member_token).await;
    join_voice(&mut owner_ws, voice).await;
    join_voice(&mut member_ws, voice).await;
    send(
        &mut member_ws,
        json!({
            "type": "voice_screen_share_start", "channel_id": voice, "stream_id": Uuid::new_v4(),
            "quality": "medium", "has_audio": false, "source_label": "Display 1",
        }),
    )
    .await;
    next_ws_event(&mut owner_ws, "screen_share_started", EVENT_TIMEOUT).await;
    let room = app.state.sfu.get_room(voice).await.expect("room");
    let seat = room.get_peer(member).await.expect("member's seat");
    drop(room);

    // The removal is held after the seat left the room; the request's
    // client gives up meanwhile.
    let pause = vc_server::ws::test_hooks::pause_voice_step(member, "leave");
    let kick = tokio::spawn(spawn_request(
        format!("{}/api/guilds/{guild}/members/{member}", server.url),
        owner_token.clone(),
        reqwest::Method::DELETE,
        None,
    ));
    tokio::time::timeout(EVENT_TIMEOUT, pause.reached.notified())
        .await
        .expect("the removal reached the pause point");
    kick.abort();
    let _ = kick.await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    pause.release.notify_one();

    let left = next_ws_event(&mut owner_ws, "voice_user_left", EVENT_TIMEOUT).await;
    assert_eq!(left["user_id"], member.to_string());
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while seat.publisher_pc.connection_state() != RTCPeerConnectionState::Closed
        || seat.subscriber_pc.connection_state() != RTCPeerConnectionState::Closed
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the removed seat's connections stayed open"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The member's slot is free again: at a limit of one, a new share starts.
    let stream = Uuid::new_v4();
    send(
        &mut owner_ws,
        json!({
            "type": "voice_screen_share_start", "channel_id": voice, "stream_id": stream,
            "quality": "medium", "has_audio": false, "source_label": "Display 1",
        }),
    )
    .await;
    loop {
        let ev = next_any_ws_event(&mut owner_ws).await;
        match ev["type"].as_str() {
            Some("screen_share_started") if ev["stream_id"] == stream.to_string() => break,
            Some("voice_error") => panic!("the new share was refused: {ev}"),
            _ => {}
        }
    }
}

/// The next JSON event on `ws`, whatever its type.
async fn next_any_ws_event(ws: &mut WsClient) -> Value {
    use futures::StreamExt;
    loop {
        let msg = tokio::time::timeout(EVENT_TIMEOUT, ws.next())
            .await
            .expect("an event")
            .expect("socket open")
            .expect("a frame");
        if let Message::Text(text) = msg {
            if let Ok(value) = serde_json::from_str::<Value>(&text) {
                return value;
            }
        }
    }
}

#[sqlx::test]
async fn channel_delete_removes_everyone(pool: PgPool) {
    let fx = fixture(&pool).await;
    let voice = create_voice_channel(&pool, fx.guild, "voice").await;
    let mut owner_ws = connect_ready(&fx.server, &fx.owner_token).await;
    let mut member_ws = connect_ready(&fx.server, &fx.member_token).await;
    join_voice(&mut owner_ws, voice).await;
    join_voice(&mut member_ws, voice).await;

    owner_request(
        &fx,
        reqwest::Method::DELETE,
        &format!("/api/channels/{voice}"),
        None,
    )
    .await;

    assert!(
        fx.app.state.sfu.get_room(voice).await.is_none(),
        "room of the deleted channel still exists"
    );
    for ws in [&mut owner_ws, &mut member_ws] {
        let removed = next_ws_event(ws, "voice_removed", EVENT_TIMEOUT).await;
        assert_eq!(removed["reason"], "channel_deleted");
        assert_eq!(removed["channel_id"], voice.to_string());
    }
}

#[sqlx::test]
async fn role_loss_removes_from_voice(pool: PgPool) {
    let fx = fixture(&pool).await;
    let voice = create_voice_channel(&pool, fx.guild, "voice").await;
    let everyone = everyone_role(&pool, fx.guild).await;
    let role = create_role(&pool, fx.guild, "speakers").await;
    set_override(
        &pool,
        voice,
        everyone,
        GuildPermissions::empty(),
        GuildPermissions::VOICE_CONNECT,
    )
    .await;
    set_override(
        &pool,
        voice,
        role,
        GuildPermissions::VOICE_CONNECT,
        GuildPermissions::empty(),
    )
    .await;
    assign_role(&pool, fx.guild, fx.member, role).await;

    let mut member_ws = connect_ready(&fx.server, &fx.member_token).await;
    join_voice(&mut member_ws, voice).await;

    owner_request(
        &fx,
        reqwest::Method::DELETE,
        &format!(
            "/api/guilds/{}/members/{}/roles/{role}",
            fx.guild, fx.member
        ),
        None,
    )
    .await;

    assert!(!in_room(&fx, voice, fx.member).await);
    let removed = next_ws_event(&mut member_ws, "voice_removed", EVENT_TIMEOUT).await;
    assert_eq!(removed["reason"], "permission_lost");
}

/// A member who keeps access stays in voice when someone else is kicked.
#[sqlx::test]
async fn unaffected_member_stays_in_voice(pool: PgPool) {
    let fx = fixture(&pool).await;
    let (other, _) = create_test_user(&pool).await;
    add_guild_member(&pool, fx.guild, other).await;
    let voice = create_voice_channel(&pool, fx.guild, "voice").await;
    let mut member_ws = connect_ready(&fx.server, &fx.member_token).await;
    join_voice(&mut member_ws, voice).await;

    owner_request(
        &fx,
        reqwest::Method::DELETE,
        &format!("/api/guilds/{}/members/{other}", fx.guild),
        None,
    )
    .await;
    assert!(in_room(&fx, voice, fx.member).await);
    expect_no_ws_event(&mut member_ws, "voice_removed", QUIET).await;
}

/// A voice participant whose access went away without a notice (here: written
/// straight to the database) is removed by the socket's periodic re-check.
#[sqlx::test]
async fn backstop_removes_voice_participant_without_notice(pool: PgPool) {
    let mut config = Config::default_for_test();
    config.session_recheck_secs = 1;
    let fx = fixture_with_config(&pool, config).await;
    let voice = create_voice_channel(&pool, fx.guild, "voice").await;
    let mut member_ws = connect_ready(&fx.server, &fx.member_token).await;
    join_voice(&mut member_ws, voice).await;

    sqlx::query("DELETE FROM guild_members WHERE guild_id = $1 AND user_id = $2")
        .bind(fx.guild)
        .bind(fx.member)
        .execute(&pool)
        .await
        .unwrap();
    let removed = next_ws_event(&mut member_ws, "voice_removed", EVENT_TIMEOUT).await;
    assert_eq!(removed["reason"], "permission_lost");
    assert!(!in_room(&fx, voice, fx.member).await);
}

// ---------------------------------------------------------------------------
// Epochs fence delivery: regain, races, cost, failure, triggers
// ---------------------------------------------------------------------------

/// A private channel (`@everyone` may not view it, `role` may) and a public
/// control channel; the member holds `role` and is subscribed to both.
struct Private {
    private: Uuid,
    control: Uuid,
    role: Uuid,
}

async fn private_channel(pool: &PgPool, fx: &Fixture) -> Private {
    let private = create_channel(pool, fx.guild, "private").await;
    let control = create_channel(pool, fx.guild, "control").await;
    let everyone = everyone_role(pool, fx.guild).await;
    let role = create_role(pool, fx.guild, "insiders").await;
    set_override(
        pool,
        private,
        everyone,
        GuildPermissions::empty(),
        GuildPermissions::VIEW_CHANNEL,
    )
    .await;
    set_override(
        pool,
        private,
        role,
        GuildPermissions::VIEW_CHANNEL,
        GuildPermissions::empty(),
    )
    .await;
    assign_role(pool, fx.guild, fx.member, role).await;
    Private {
        private,
        control,
        role,
    }
}

async fn request_as(
    fx: &Fixture,
    token: &str,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
) {
    let mut req = reqwest::Client::new()
        .request(method.clone(), format!("{}{path}", fx.server.url))
        .bearer_auth(token);
    if let Some(body) = body {
        req = req.json(&body);
    }
    let resp = req.send().await.expect("request");
    let status = resp.status();
    assert!(
        status.is_success(),
        "{method} {path}: {status} {}",
        resp.text().await.unwrap_or_default()
    );
}

/// The next `message_new` the socket gets; panics on anything else in the
/// way that is a `message_new` of another content.
async fn next_message(ws: &mut WsClient) -> Value {
    next_ws_event(ws, "message_new", EVENT_TIMEOUT).await
}

/// Post `content` to `cut`, then a control message to `control`: events of
/// one socket keep their order, so receiving the control message first
/// proves the `cut` message was not delivered (no fixed wait needed).
async fn assert_cut_off_before_control(fx: &Fixture, ws: &mut WsClient, cut: Uuid, control: Uuid) {
    post_message(fx, cut, "must not arrive").await;
    post_message(fx, control, "control").await;
    let ev = next_message(ws).await;
    assert_eq!(
        ev["message"]["content"], "control",
        "a message of the revoked channel was delivered: {ev}"
    );
}

async fn remove_role(fx: &Fixture, role: Uuid) {
    owner_request(
        fx,
        reqwest::Method::DELETE,
        &format!(
            "/api/guilds/{}/members/{}/roles/{role}",
            fx.guild, fx.member
        ),
        None,
    )
    .await;
}

async fn grant_role(fx: &Fixture, role: Uuid) {
    owner_request(
        fx,
        reqwest::Method::POST,
        &format!(
            "/api/guilds/{}/members/{}/roles/{role}",
            fx.guild, fx.member
        ),
        None,
    )
    .await;
}

/// The role removal commits and the next message is published
/// before the socket was woken (wake path disabled): delivery itself is
/// fenced by the epoch, no notice involved.
#[sqlx::test]
async fn message_after_commit_is_fenced_without_any_wake(pool: PgPool) {
    let fx = fixture(&pool).await;
    let p = private_channel(&pool, &fx).await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, p.private).await;
    subscribe(&mut ws, p.control).await;
    assert_receives(&fx, &mut ws, p.private).await;

    remove_role(&fx, p.role).await;
    assert_cut_off_before_control(&fx, &mut ws, p.private, p.control).await;
}

/// An event already queued for the socket when access shrinks is
/// not written.
#[sqlx::test]
async fn queued_message_is_not_written_after_revocation(pool: PgPool) {
    let fx = fixture(&pool).await;
    let p = private_channel(&pool, &fx).await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, p.private).await;
    subscribe(&mut ws, p.control).await;
    assert_receives(&fx, &mut ws, p.private).await;

    let pause = vc_server::ws::test_hooks::pause_before_channel_write(fx.member);
    post_message(&fx, p.private, "queued").await;
    // The message sits in the socket's queue, its write is held.
    pause.reached.notified().await;
    remove_role(&fx, p.role).await;
    pause.release.notify_one();

    post_message(&fx, p.control, "control").await;
    let ev = next_message(&mut ws).await;
    assert_eq!(
        ev["message"]["content"], "control",
        "queued message written: {ev}"
    );
}

/// Access that comes back restores the live feed without any
/// client action (no new `subscribe`).
#[sqlx::test]
async fn regained_role_restores_events_without_resubscribe(pool: PgPool) {
    let fx = fixture(&pool).await;
    let p = private_channel(&pool, &fx).await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, p.private).await;
    subscribe(&mut ws, p.control).await;

    remove_role(&fx, p.role).await;
    assert_cut_off_before_control(&fx, &mut ws, p.private, p.control).await;

    grant_role(&fx, p.role).await;
    post_message(&fx, p.private, "back").await;
    assert_eq!(next_message(&mut ws).await["message"]["content"], "back");
}

/// Regain through a channel override: deny, then delete the override.
#[sqlx::test]
async fn removed_override_restores_events(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let control = create_channel(&pool, fx.guild, "control").await;
    let everyone = everyone_role(&pool, fx.guild).await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    subscribe(&mut ws, control).await;

    let path = format!("/api/channels/{channel}/overrides/{everyone}");
    owner_request(
        &fx,
        reqwest::Method::PUT,
        &path,
        Some(json!({ "allow": 0, "deny": GuildPermissions::VIEW_CHANNEL.bits() })),
    )
    .await;
    assert_cut_off_before_control(&fx, &mut ws, channel, control).await;

    owner_request(&fx, reqwest::Method::DELETE, &path, None).await;
    post_message(&fx, channel, "back").await;
    assert_eq!(next_message(&mut ws).await["message"]["content"], "back");
}

/// `subscribe` checked access, then a revocation committed before
/// the result was recorded: the subscribe checks again and is refused.
#[sqlx::test]
async fn subscribe_racing_a_revocation_is_refused(pool: PgPool) {
    let fx = fixture(&pool).await;
    let p = private_channel(&pool, &fx).await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, p.control).await;

    let pause = vc_server::ws::test_hooks::pause_subscribe_after_check(fx.member);
    send(
        &mut ws,
        json!({ "type": "subscribe", "channel_id": p.private }),
    )
    .await;
    pause.reached.notified().await;
    remove_role(&fx, p.role).await;
    pause.release.notify_one();

    let err = next_ws_event(&mut ws, "error", EVENT_TIMEOUT).await;
    assert_eq!(err["code"], "FORBIDDEN");
    assert_cut_off_before_control(&fx, &mut ws, p.private, p.control).await;
}

/// The other order: `subscribe` was refused on its first check, a
/// grant committed before the result was recorded: it checks again and is
/// accepted.
#[sqlx::test]
async fn subscribe_racing_a_grant_is_accepted(pool: PgPool) {
    let fx = fixture(&pool).await;
    let p = private_channel(&pool, &fx).await;
    remove_role(&fx, p.role).await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;

    let pause = vc_server::ws::test_hooks::pause_subscribe_after_check(fx.member);
    send(
        &mut ws,
        json!({ "type": "subscribe", "channel_id": p.private }),
    )
    .await;
    pause.reached.notified().await;
    grant_role(&fx, p.role).await;
    pause.release.notify_one();

    let ack = next_ws_event(&mut ws, "subscribed", EVENT_TIMEOUT).await;
    assert_eq!(ack["channel_id"], p.private.to_string());
    assert_receives(&fx, &mut ws, p.private).await;
}

/// A revocation right after the subscribe was recorded.
#[sqlx::test]
async fn revocation_after_subscribe_cuts_off(pool: PgPool) {
    let fx = fixture(&pool).await;
    let p = private_channel(&pool, &fx).await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, p.control).await;
    subscribe(&mut ws, p.private).await;
    remove_role(&fx, p.role).await;
    assert_cut_off_before_control(&fx, &mut ws, p.private, p.control).await;
}

/// Many role edits in a row cost each socket a bounded number of
/// batched reads, independent of the number of edits and subscriptions.
#[sqlx::test]
async fn rapid_role_edits_coalesce_into_few_reads(pool: PgPool) {
    const SOCKETS: usize = 3;
    const CHANNELS: usize = 20;
    const EDITS: usize = 50;
    let fx = fixture(&pool).await;
    let mut channels = Vec::new();
    for i in 0..CHANNELS {
        channels.push(create_channel(&pool, fx.guild, &format!("c{i}")).await);
    }
    let mut sockets = Vec::new();
    for _ in 0..SOCKETS {
        let mut ws = connect_ready(&fx.server, &fx.member_token).await;
        for channel in &channels {
            subscribe(&mut ws, *channel).await;
        }
        sockets.push(ws);
    }

    vc_server::ws::test_hooks::count_access_reads(fx.member);
    for _ in 0..EDITS {
        vc_server::ws::access::access_changed(&fx.app.state, guild_roles_bumped(fx.guild).await)
            .await;
    }
    // Every socket revalidates once after the debounce...
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while vc_server::ws::test_hooks::access_reads(fx.member).0 < SOCKETS {
        assert!(tokio::time::Instant::now() < deadline, "no revalidation");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // ...and a message afterwards needs no further read.
    post_message(&fx, channels[0], "after").await;
    for ws in &mut sockets {
        assert_eq!(next_message(ws).await["message"]["content"], "after");
    }
    let (revalidations, reads) = vc_server::ws::test_hooks::access_reads(fx.member);
    // At most two coalesced runs per socket (a bump can land during the
    // first), one batched read each (only server channels requested).
    assert!(
        revalidations <= 2 * SOCKETS && reads <= 2 * SOCKETS,
        "{EDITS} edits cost {revalidations} revalidations / {reads} reads for {SOCKETS} sockets"
    );
}

/// A change to one account's access without a database write (its epoch
/// moves), through the production wrapper.
async fn user_bumped(guild: Uuid, user: Uuid) {
    let change = vc_server::ws::access::AccessChange::MemberRolesChanged {
        guild_id: guild,
        user_id: user,
    };
    let written = std::future::ready(Ok::<(), std::convert::Infallible>(()));
    match vc_server::ws::access::bump_after(change, written).await {
        Ok(((), _bumped)) => {}
        Err(never) => match never {},
    }
}

/// A server-wide access change without a database write, through the
/// production wrapper (the only way to get the proof `access_changed` takes).
async fn guild_roles_bumped(guild: Uuid) -> vc_server::ws::access::Bumped {
    let change = vc_server::ws::access::AccessChange::GuildRolesChanged { guild_id: guild };
    let written = std::future::ready(Ok::<(), std::convert::Infallible>(()));
    match vc_server::ws::access::bump_after(change, written).await {
        Ok(((), bumped)) => bumped,
        Err(never) => match never {},
    }
}

/// Send `ping` and read until its `pong`: frames of one socket keep their
/// order, so everything queued for the socket before the ping has been
/// written or dropped by then. Returns the events seen before the pong.
async fn until_pong(ws: &mut WsClient) -> Vec<Value> {
    use futures::StreamExt;
    send(ws, json!({ "type": "ping" })).await;
    let mut events = Vec::new();
    let wait = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    let event: Value = serde_json::from_str(&text).unwrap();
                    if event["type"] == "pong" {
                        return;
                    }
                    events.push(event);
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended before the pong: {other:?}"),
            }
        }
    };
    tokio::time::timeout(EVENT_TIMEOUT, wait)
        .await
        .expect("no pong");
    events
}

/// Like [`until_pong`] for a socket that the change under test also closes
/// (its session ends): the events seen until the pong or the end of the
/// socket, whichever comes first.
async fn until_pong_or_end(ws: &mut WsClient) -> Vec<Value> {
    use futures::StreamExt;
    let _ = ws
        .send(Message::Text(json!({ "type": "ping" }).to_string().into()))
        .await;
    let mut events = Vec::new();
    let wait = async {
        while let Some(Ok(frame)) = ws.next().await {
            match frame {
                Message::Text(text) => {
                    let event: Value = serde_json::from_str(&text).unwrap();
                    if event["type"] == "pong" {
                        return;
                    }
                    events.push(event);
                }
                Message::Close(_) => return,
                _ => {}
            }
        }
    };
    tokio::time::timeout(EVENT_TIMEOUT, wait)
        .await
        .expect("neither a pong nor the end of the socket");
    events
}

fn assert_none_of_type(events: &[Value], event_type: &str) {
    assert!(
        !events.iter().any(|e| e["type"] == event_type),
        "{event_type} written on revoked access: {events:?}"
    );
}

/// Frames until the server's Close: the events seen, and the close code and
/// reason.
async fn until_close(ws: &mut WsClient) -> (Vec<Value>, u16, String) {
    use futures::StreamExt;
    let mut events = Vec::new();
    let wait = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => events.push(serde_json::from_str(&text).unwrap()),
                Some(Ok(Message::Close(Some(frame)))) => {
                    return (u16::from(frame.code), frame.reason.to_string());
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended without a close frame: {other:?}"),
            }
        }
    };
    let (code, reason) = tokio::time::timeout(EVENT_TIMEOUT, wait)
        .await
        .expect("no close frame");
    (events, code, reason)
}

/// A revalidation that fails (database error) drops the
/// scope's events (fail closed) and retries with backoff; once it recovers,
/// the socket that dropped something closes with 1011 `RESYNC` (spread over
/// up to 3 s) so the client reconnects and catches up — never right away.
#[sqlx::test]
async fn failed_revalidation_fails_closed_then_asks_for_resync(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    assert_receives(&fx, &mut ws, channel).await;

    vc_server::ws::test_hooks::fail_access_reads(fx.member, 2);
    let bumped_at = tokio::time::Instant::now();
    vc_server::ws::access::access_changed(&fx.app.state, guild_roles_bumped(fx.guild).await).await;
    // The first write after the bump fails its revalidation: dropped.
    post_message(&fx, channel, "while failing").await;

    let (events, code, reason) = until_close(&mut ws).await;
    assert!(
        !events
            .iter()
            .any(|e| e["type"] == "message_new" && e["message"]["content"] == "while failing"),
        "dropped message delivered: {events:?}"
    );
    assert_eq!((code, reason.as_str()), (1011, "RESYNC"));
    // Retries at 250 ms and 500 ms: not before the recovery.
    assert!(bumped_at.elapsed() >= Duration::from_millis(700));
}

/// A failing revalidation that dropped nothing recovers without a close.
#[sqlx::test]
async fn failed_revalidation_without_drops_keeps_the_socket(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;

    vc_server::ws::test_hooks::count_access_reads(fx.member);
    vc_server::ws::test_hooks::fail_access_reads(fx.member, 1);
    vc_server::ws::access::access_changed(&fx.app.state, guild_roles_bumped(fx.guild).await).await;
    // The woken revalidation fails, its retry succeeds.
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while vc_server::ws::test_hooks::access_reads(fx.member).0 < 2 {
        assert!(tokio::time::Instant::now() < deadline, "no retry");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_receives(&fx, &mut ws, channel).await;
    // No resync close within its whole spread window (expect_no_ws_event
    // panics on a close frame); a negative check needs the full window.
    expect_no_ws_event(&mut ws, "error", Duration::from_millis(3200)).await;
}

// --- Every trigger --------------------------------------------------------

/// A role's permission edit (on the role that grants the channel).
#[sqlx::test]
async fn trigger_role_permission_edit(pool: PgPool) {
    let fx = fixture(&pool).await;
    let control = create_channel(&pool, fx.guild, "control").await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let everyone = everyone_role(&pool, fx.guild).await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    subscribe(&mut ws, control).await;
    // Overrides keep the control channel visible.
    set_override(
        &pool,
        control,
        everyone,
        GuildPermissions::VIEW_CHANNEL,
        GuildPermissions::empty(),
    )
    .await;
    owner_request(
        &fx,
        reqwest::Method::PATCH,
        &format!("/api/guilds/{}/roles/{everyone}", fx.guild),
        Some(json!({ "permissions": GuildPermissions::SEND_MESSAGES.bits() })),
    )
    .await;
    assert_cut_off_before_control(&fx, &mut ws, channel, control).await;
}

/// Deleting the role that granted the channel.
#[sqlx::test]
async fn trigger_role_delete(pool: PgPool) {
    let fx = fixture(&pool).await;
    let p = private_channel(&pool, &fx).await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, p.private).await;
    subscribe(&mut ws, p.control).await;
    owner_request(
        &fx,
        reqwest::Method::DELETE,
        &format!("/api/guilds/{}/roles/{}", fx.guild, p.role),
        None,
    )
    .await;
    assert_cut_off_before_control(&fx, &mut ws, p.private, p.control).await;
}

/// Leaving the server (own request).
#[sqlx::test]
async fn trigger_leave_server(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    request_as(
        &fx,
        &fx.member_token,
        reqwest::Method::POST,
        &format!("/api/guilds/{}/leave", fx.guild),
        None,
    )
    .await;
    assert_message_cut_off(&fx, &mut ws, channel).await;
}

/// Removing one's own reaction removes a reaction role (and the channel it
/// granted); the member also leaves the voice room it gave access to.
#[sqlx::test]
async fn trigger_reaction_role_removal(pool: PgPool) {
    let fx = fixture(&pool).await;
    let p = private_channel(&pool, &fx).await;
    // The member gets the role through a reaction, not by assignment.
    sqlx::query("DELETE FROM guild_member_roles WHERE user_id = $1")
        .bind(fx.member)
        .execute(&pool)
        .await
        .unwrap();
    let everyone = everyone_role(&pool, fx.guild).await;
    sqlx::query("UPDATE guild_roles SET permissions = $2 WHERE id = $1")
        .bind(everyone)
        .bind((member_perms() | GuildPermissions::ADD_REACTIONS).to_db())
        .execute(&pool)
        .await
        .unwrap();
    let voice = create_voice_channel(&pool, fx.guild, "voice").await;
    set_override(
        &pool,
        voice,
        everyone,
        GuildPermissions::empty(),
        GuildPermissions::VOICE_CONNECT,
    )
    .await;
    set_override(
        &pool,
        voice,
        p.role,
        GuildPermissions::VOICE_CONNECT,
        GuildPermissions::empty(),
    )
    .await;
    let msg = super::helpers::insert_message(&pool, p.control, fx.owner, "pick a role").await;
    sqlx::query(
        "INSERT INTO reaction_role_bindings (guild_id, channel_id, message_id, emoji, role_id, mode)
         VALUES ($1, $2, $3, '🎨', $4, 'toggle')",
    )
    .bind(fx.guild)
    .bind(p.control)
    .bind(msg)
    .bind(p.role)
    .execute(&pool)
    .await
    .unwrap();
    let reactions = format!("/api/channels/{}/messages/{msg}/reactions", p.control);
    request_as(
        &fx,
        &fx.member_token,
        reqwest::Method::PUT,
        &reactions,
        Some(json!({ "emoji": "🎨" })),
    )
    .await;

    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, p.private).await;
    subscribe(&mut ws, p.control).await;
    join_voice(&mut ws, voice).await;

    request_as(
        &fx,
        &fx.member_token,
        reqwest::Method::DELETE,
        &format!("{reactions}/🎨"),
        None,
    )
    .await;
    assert!(!in_room(&fx, voice, fx.member).await, "still in voice");
    let removed = next_ws_event(&mut ws, "voice_removed", EVENT_TIMEOUT).await;
    assert_eq!(removed["reason"], "permission_lost");
    assert_cut_off_before_control(&fx, &mut ws, p.private, p.control).await;
}

/// Leaving a group DM: the leaver's socket stops getting it and leaves its
/// call; the others keep it.
#[sqlx::test]
async fn trigger_group_dm_leave(pool: PgPool) {
    let fx = fixture(&pool).await;
    let (third, _) = create_test_user(&pool).await;
    let dm = vc_server::chat::dm::create_group_dm(&pool, fx.owner, &[fx.member, third], None)
        .await
        .expect("group DM");
    let control = create_channel(&pool, fx.guild, "control").await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, dm.id).await;
    subscribe(&mut ws, control).await;
    join_voice(&mut ws, dm.id).await;
    assert_receives(&fx, &mut ws, dm.id).await;

    request_as(
        &fx,
        &fx.member_token,
        reqwest::Method::POST,
        &format!("/api/dm/{}/leave", dm.id),
        None,
    )
    .await;
    assert!(
        !in_room(&fx, dm.id, fx.member).await,
        "still in the DM call"
    );
    let removed = next_ws_event(&mut ws, "voice_removed", EVENT_TIMEOUT).await;
    assert_eq!(removed["reason"], "permission_lost");
    assert_cut_off_before_control(&fx, &mut ws, dm.id, control).await;
}

/// An admin event marked with a fresh name, so a test can tell it from
/// events published earlier that may still be on their way.
fn admin_event() -> (ServerEvent, String) {
    let name = format!("marker-{}", Uuid::new_v4());
    let event = ServerEvent::AdminUserUnbanned {
        user_id: Uuid::new_v4(),
        username: name.clone(),
    };
    (event, name)
}

/// Reads frames until an admin event named in `names` arrives (`true`) or
/// `stop` frame type arrives / `wait` ends (`false`).
async fn admin_event_among(
    ws: &mut WsClient,
    names: &[String],
    stop: Option<&str>,
    wait: Duration,
) -> bool {
    use futures::StreamExt;
    let read = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    let v: Value = serde_json::from_str(&text).unwrap();
                    if v["type"] == "admin_user_unbanned"
                        && names.iter().any(|n| v["username"] == n.as_str())
                    {
                        return true;
                    }
                    if stop.is_some_and(|t| v["type"] == t) {
                        return false;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended: {other:?}"),
            }
        }
    };
    tokio::time::timeout(wait, read).await.unwrap_or(false)
}

/// Publishes admin events until one of them reaches `ws` (the subscription
/// is live), or fails after [`EVENT_TIMEOUT`].
async fn admin_events_arrive(app: &TestApp, ws: &mut WsClient, why: &str) {
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    let mut names = Vec::new();
    loop {
        let (event, name) = admin_event();
        names.push(name);
        vc_server::ws::broadcast_admin_event(&app.state.redis, &event)
            .await
            .expect("publish");
        if admin_event_among(ws, &names, None, Duration::from_millis(200)).await {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "{why}");
    }
}

/// Publishes `n` marked admin events, then a marked control frame on the
/// user's own feed (`channel_read`, always written). Both go through the
/// same Valkey connection, forwarder and writer in publish order, so an
/// admin event that is going to be written arrives before the control
/// frame. Returns how many of the `n` arrived before it; fails if the
/// control frame does not arrive.
async fn admin_events_before_control(
    app: &TestApp,
    ws: &mut WsClient,
    user: Uuid,
    n: usize,
) -> usize {
    use futures::StreamExt;
    let mut names = Vec::new();
    for _ in 0..n {
        let (event, name) = admin_event();
        names.push(name);
        vc_server::ws::broadcast_admin_event(&app.state.redis, &event)
            .await
            .expect("publish");
    }
    let control = Uuid::new_v4();
    vc_server::ws::broadcast_to_user(
        &app.state.redis,
        user,
        &ServerEvent::ChannelRead {
            channel_id: control,
            last_read_message_id: None,
        },
    )
    .await
    .expect("publish control");
    let read = async {
        let mut arrived = 0;
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    let v: Value = serde_json::from_str(&text).unwrap();
                    if v["type"] == "admin_user_unbanned"
                        && names.iter().any(|n| v["username"] == n.as_str())
                    {
                        arrived += 1;
                    }
                    if v["type"] == "channel_read" && v["channel_id"] == control.to_string() {
                        return arrived;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended: {other:?}"),
            }
        }
    };
    tokio::time::timeout(EVENT_TIMEOUT, read)
        .await
        .expect("the control frame did not arrive")
}

/// An admin event published after the change is not written.
async fn admin_events_stopped(app: &TestApp, ws: &mut WsClient, user: Uuid) {
    assert_eq!(
        admin_events_before_control(app, ws, user, 1).await,
        0,
        "admin event after the elevation ended"
    );
}

async fn de_elevate(server: &TestServer, token: &str) {
    let resp = reqwest::Client::new()
        .delete(format!("{}/api/admin/elevate", server.url))
        .bearer_auth(token)
        .send()
        .await
        .expect("de-elevate");
    assert!(resp.status().is_success(), "de-elevate: {}", resp.status());
}

/// Ending the admin elevation stops admin events at once (no backstop).
#[sqlx::test]
async fn trigger_de_elevation_stops_admin_events(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let server = spawn_test_server(app.router.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let token = create_elevated_session(&pool, &app.config, admin).await;

    let mut ws = connect_ready(&server, &token).await;
    send(&mut ws, json!({ "type": "admin_subscribe" })).await;
    admin_events_arrive(&app, &mut ws, "no admin event").await;

    de_elevate(&server, &token).await;
    admin_events_stopped(&app, &mut ws, admin).await;
}

/// The socket keeps its admin subscription through a de-elevation whose
/// re-check has completed: elevating again restores the admin events on
/// the same socket without a new `admin_subscribe`.
#[sqlx::test]
async fn re_elevation_restores_admin_events(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let server = spawn_test_server(app.router.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let (sid, token) = create_session_with_token(&pool, &app.config, admin).await;
    let elevate = || async {
        grant_step_up(&pool, sid, "admin.elevate", "").await;
        let resp = reqwest::Client::new()
            .post(format!("{}/api/admin/elevate", server.url))
            .bearer_auth(&token)
            .json(&json!({ "reason": null }))
            .send()
            .await
            .expect("elevate");
        assert!(resp.status().is_success(), "elevate: {}", resp.status());
    };

    elevate().await;
    let mut ws = connect_ready(&server, &token).await;
    send(&mut ws, json!({ "type": "admin_subscribe" })).await;
    admin_events_arrive(&app, &mut ws, "no admin event").await;

    de_elevate(&server, &token).await;
    admin_events_stopped(&app, &mut ws, admin).await;
    // Let the re-check that the de-elevation woke complete ("not
    // elevated" at the epoch that holds): an idle socket revalidates
    // within 250 ms of a bump.
    tokio::time::sleep(Duration::from_secs(1)).await;
    admin_events_stopped(&app, &mut ws, admin).await;

    elevate().await;
    admin_events_arrive(&app, &mut ws, "admin events did not come back").await;
}

/// An elevation that expires (no request, no epoch moving) stops admin
/// events with the next event, not with the next periodic check.
#[sqlx::test]
async fn expired_elevation_stops_admin_events(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let server = spawn_test_server(app.router.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let token = create_elevated_session(&pool, &app.config, admin).await;
    let mut ws = connect_ready(&server, &token).await;
    send(&mut ws, json!({ "type": "admin_subscribe" })).await;
    admin_events_arrive(&app, &mut ws, "no admin event").await;

    sqlx::query(
        "UPDATE elevated_sessions
            SET elevated_at = NOW() - INTERVAL '20 minutes',
                expires_at = NOW() - INTERVAL '5 minutes'
          WHERE user_id = $1",
    )
    .bind(admin)
    .execute(&pool)
    .await
    .unwrap();
    admin_events_stopped(&app, &mut ws, admin).await;
}

/// A demotion committed by another process (the admin CLI deletes the
/// role and the elevations; this process's epochs do not move) stops admin
/// events with the next event.
#[sqlx::test]
async fn demotion_by_another_process_stops_admin_events(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let server = spawn_test_server(app.router.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let token = create_elevated_session(&pool, &app.config, admin).await;
    let mut ws = connect_ready(&server, &token).await;
    send(&mut ws, json!({ "type": "admin_subscribe" })).await;
    admin_events_arrive(&app, &mut ws, "no admin event").await;

    let mut tx = pool.begin().await.unwrap();
    for statement in [
        "DELETE FROM system_admins WHERE user_id = $1",
        "DELETE FROM elevated_sessions WHERE user_id = $1",
    ] {
        sqlx::query(statement)
            .bind(admin)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
    admin_events_stopped(&app, &mut ws, admin).await;
}

/// Each admin event costs an elevated socket an access read; a socket that
/// was refused costs none. Other tests publish on the same admin channel,
/// so the elevated socket's count is a lower bound here (the exact one read
/// per frame is `a_positive_admin_decision_is_never_reused`).
#[sqlx::test]
async fn admin_events_cost_one_read_per_elevated_socket(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let server = spawn_test_server(app.router.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let token = create_elevated_session(&pool, &app.config, admin).await;
    let mut ws = connect_ready(&server, &token).await;
    send(&mut ws, json!({ "type": "admin_subscribe" })).await;
    // Client frames are handled in order: after the pong the subscription
    // is recorded, and no publish of this test is still in flight.
    until_pong(&mut ws).await;

    let (other, _) = create_test_user(&pool).await;
    let other_token = generate_access_token(&app.config, other);
    let mut other_ws = connect_ready(&server, &other_token).await;
    send(&mut other_ws, json!({ "type": "admin_subscribe" })).await;
    let refused = next_ws_event(&mut other_ws, "error", EVENT_TIMEOUT).await;
    assert_eq!(refused["code"], "ADMIN_NOT_ELEVATED");

    vc_server::ws::test_hooks::count_access_reads(admin);
    vc_server::ws::test_hooks::count_access_reads(other);
    assert_eq!(
        admin_events_before_control(&app, &mut ws, admin, 3).await,
        3
    );
    let reads = vc_server::ws::test_hooks::access_reads(admin).0;
    assert!(reads >= 3, "{reads} reads for 3 admin events");
    assert_eq!(
        admin_events_before_control(&app, &mut other_ws, other, 3).await,
        0
    );
    assert_eq!(vc_server::ws::test_hooks::access_reads(other), (0, 0));
}

/// One `admin_subscribe` (or `admin_unsubscribe`) through the client
/// message handler; returns the error the client is sent, if any.
async fn admin_request(
    app: &TestApp,
    access: &std::sync::Arc<vc_server::ws::access::SocketAccess>,
    user: Uuid,
    kind: &str,
) -> Option<(String, String)> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let mut msg_state = vc_server::ws::ClientMessageState::default();
    let text = json!({ "type": kind }).to_string();
    vc_server::ws::handle_client_message(&text, user, &app.state, &tx, access, &mut msg_state)
        .await
        .expect("handled");
    drop(tx);
    match rx.recv().await {
        None => None,
        Some(vc_server::ws::OutboundMsg::Event(ServerEvent::Error { code, message })) => {
            Some((code, message))
        }
        Some(other) => panic!("unexpected {other:?}"),
    }
}

/// The three answers to `admin_subscribe`, against the database and
/// without a socket around the access state (other tests publish on the
/// shared admin channel). Not elevated: `ADMIN_NOT_ELEVATED` with its
/// message, read once however often the client asks; the request is kept
/// and delivery starts with the elevation, without a new request. Elevated
/// (a new user epoch, read for the request itself): no reply, and admin
/// events are written. A check that cannot be made:
/// `SERVICE_UNAVAILABLE`; the request is kept and the retry decides it.
/// `admin_unsubscribe` ends the request.
#[sqlx::test]
async fn admin_subscribe_answers_and_keeps_the_request(pool: PgPool) {
    use vc_server::ws::access::SocketAccess;
    use vc_server::ws::test_hooks::{access_reads, count_access_reads, fail_access_reads};
    let app = TestApp::with_pool(pool.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let (sid, _) = create_session_with_token(&pool, &app.config, admin).await;
    let access = SocketAccess::for_session(admin, Some(sid), app.state.db.clone());
    let not_elevated = Some((
        "ADMIN_NOT_ELEVATED".to_string(),
        "Must be an elevated admin to subscribe to admin events".to_string(),
    ));

    // Not elevated: read once.
    count_access_reads(admin);
    let refused = admin_request(&app, &access, admin, "admin_subscribe").await;
    assert_eq!(refused, not_elevated);
    assert!(access.admin_subscribed() && !access.admin_allowed());
    assert!(!access.admit_admin().await);
    assert_eq!(access_reads(admin).0, 1);
    // Asking again, also after an unsubscribe, is answered the same: the
    // socket's refusal stands for its user epoch.
    for _ in 0..3 {
        let again = admin_request(&app, &access, admin, "admin_subscribe").await;
        assert_eq!(again, not_elevated);
    }
    assert_eq!(
        admin_request(&app, &access, admin, "admin_unsubscribe").await,
        None
    );
    assert!(!access.admin_subscribed());
    let again = admin_request(&app, &access, admin, "admin_subscribe").await;
    assert_eq!(again, not_elevated);
    assert_eq!(access_reads(admin).0, 1, "read again for a refused socket");

    // The elevation (committed, epoch bumped) is all it takes.
    sqlx::query(
        "INSERT INTO elevated_sessions (user_id, session_id, ip_address, expires_at, reason)
         VALUES ($1, $2, '127.0.0.1', NOW() + INTERVAL '15 minutes', 'test')",
    )
    .bind(admin)
    .bind(sid)
    .execute(&pool)
    .await
    .unwrap();
    user_bumped(Uuid::new_v4(), admin).await;
    assert!(
        access.admit_admin().await,
        "no delivery after the elevation"
    );

    // Elevated: no reply. The new user epoch gets a read of its own, also
    // within the cooldown of the first request.
    assert_eq!(
        admin_request(&app, &access, admin, "admin_subscribe").await,
        None
    );
    assert_eq!(
        access_reads(admin).0,
        3,
        "one read for the frame, one for the request"
    );
    assert!(access.admin_allowed() && access.admit_admin().await);

    // `admin_unsubscribe` ends the request.
    assert_eq!(
        admin_request(&app, &access, admin, "admin_unsubscribe").await,
        None
    );
    assert!(!access.admin_subscribed() && !access.admit_admin().await);

    // The check cannot be made (on another socket of the session).
    let access = SocketAccess::for_session(admin, Some(sid), app.state.db.clone());
    fail_access_reads(admin, 1);
    let undecided = admin_request(&app, &access, admin, "admin_subscribe").await;
    assert_eq!(
        undecided,
        Some((
            "SERVICE_UNAVAILABLE".to_string(),
            "Admin access could not be checked yet; events follow once it is".to_string()
        ))
    );
    assert!(access.admin_subscribed() && !access.admin_allowed());
    // What the socket does when the retry is due.
    let retry = access.retry_at().expect("a retry is due");
    tokio::time::sleep_until(retry).await;
    assert!(access.refresh().await.is_ok());
    assert!(access.admin_allowed() && access.admit_admin().await);
    assert!(access.retry_at().is_none());
    assert!(!access.take_resync(), "nothing was dropped meanwhile");
}

/// A voice join whose permission check passed, then the role that
/// allowed it was removed before the peer was added: the peer is not
/// admitted.
#[sqlx::test]
async fn voice_join_racing_a_revocation_is_not_admitted(pool: PgPool) {
    let fx = fixture(&pool).await;
    let voice = create_voice_channel(&pool, fx.guild, "voice").await;
    let everyone = everyone_role(&pool, fx.guild).await;
    let role = create_role(&pool, fx.guild, "speakers").await;
    set_override(
        &pool,
        voice,
        everyone,
        GuildPermissions::empty(),
        GuildPermissions::VOICE_CONNECT,
    )
    .await;
    set_override(
        &pool,
        voice,
        role,
        GuildPermissions::VOICE_CONNECT,
        GuildPermissions::empty(),
    )
    .await;
    assign_role(&pool, fx.guild, fx.member, role).await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;

    let pause = vc_server::ws::test_hooks::pause_voice_join_after_check(fx.member);
    send(
        &mut ws,
        json!({ "type": "voice_join", "channel_id": voice }),
    )
    .await;
    pause.reached.notified().await;
    remove_role(&fx, role).await;
    pause.release.notify_one();

    let err = next_ws_event(&mut ws, "voice_error", EVENT_TIMEOUT).await;
    assert!(
        err["message"].as_str().unwrap_or_default().len() > 0,
        "voice_error without message: {err}"
    );
    assert!(
        !in_room(&fx, voice, fx.member).await,
        "revoked join admitted"
    );
}

// ---------------------------------------------------------------------------
// The windows: paused right after the commit
// ---------------------------------------------------------------------------

/// The epoch the trigger bumps (user or server).
fn epoch_of(scope_id: Uuid) -> (u64, u64) {
    let r = vc_server::ws::access::registry();
    (
        r.snapshot(scope_id, None).user,
        r.snapshot(Uuid::nil(), Some(scope_id))
            .guild
            .unwrap_or_default(),
    )
}

/// Run `request` with a pause right after its commit and bump; at
/// that moment (before any post-commit cleanup of the request) the epoch of
/// `scope_id` has already moved, and `check` (e.g. a cut-off check) runs.
/// A trigger whose bump is not the first thing after its commit never
/// reaches the pause and fails on the timeout.
async fn fenced_at_commit<R, C>(scope_id: Uuid, request: R, check: C)
where
    R: std::future::Future<Output = ()> + Send + 'static,
    C: std::future::Future<Output = ()>,
{
    let before = epoch_of(scope_id);
    let pause = vc_server::ws::test_hooks::pause_after_access_bump(scope_id);
    let running = tokio::spawn(request);
    tokio::time::timeout(EVENT_TIMEOUT, pause.reached.notified())
        .await
        .expect("the trigger did not bump right after its commit");
    assert_ne!(epoch_of(scope_id), before, "epoch not moved at the commit");
    check.await;
    pause.release.notify_one();
    running.await.expect("request task");
}

fn spawn_request(
    url: String,
    token: String,
    method: reqwest::Method,
    body: Option<Value>,
) -> impl std::future::Future<Output = ()> + Send + 'static {
    async move {
        let mut req = reqwest::Client::new()
            .request(method.clone(), &url)
            .bearer_auth(token);
        if let Some(body) = body {
            req = req.json(&body);
        }
        let resp = req.send().await.expect("request");
        assert!(
            resp.status().is_success(),
            "{method} {url}: {}",
            resp.status()
        );
    }
}

/// A DM between owner and member as a control channel that survives server
/// changes.
async fn dm_control(pool: &PgPool, fx: &Fixture) -> Uuid {
    let (third, _) = create_test_user(pool).await;
    vc_server::chat::dm::create_group_dm(pool, fx.owner, &[fx.member, third], None)
        .await
        .expect("group DM")
        .id
}

#[sqlx::test]
async fn kick_fences_before_presence_cleanup(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let control = dm_control(&pool, &fx).await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    subscribe(&mut ws, control).await;
    let url = format!(
        "{}/api/guilds/{}/members/{}",
        fx.server.url, fx.guild, fx.member
    );
    fenced_at_commit(
        fx.member,
        spawn_request(url, fx.owner_token.clone(), reqwest::Method::DELETE, None),
        assert_cut_off_before_control(&fx, &mut ws, channel, control),
    )
    .await;
}

#[sqlx::test]
async fn leave_fences_before_presence_cleanup(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let control = dm_control(&pool, &fx).await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    subscribe(&mut ws, control).await;
    let url = format!("{}/api/guilds/{}/leave", fx.server.url, fx.guild);
    fenced_at_commit(
        fx.member,
        spawn_request(url, fx.member_token.clone(), reqwest::Method::POST, None),
        assert_cut_off_before_control(&fx, &mut ws, channel, control),
    )
    .await;
}

#[sqlx::test]
async fn role_removal_fences_at_commit(pool: PgPool) {
    let fx = fixture(&pool).await;
    let p = private_channel(&pool, &fx).await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, p.private).await;
    subscribe(&mut ws, p.control).await;
    let url = format!(
        "{}/api/guilds/{}/members/{}/roles/{}",
        fx.server.url, fx.guild, fx.member, p.role
    );
    fenced_at_commit(
        fx.member,
        spawn_request(url, fx.owner_token.clone(), reqwest::Method::DELETE, None),
        assert_cut_off_before_control(&fx, &mut ws, p.private, p.control),
    )
    .await;
}

#[sqlx::test]
async fn override_fences_at_commit(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let control = create_channel(&pool, fx.guild, "control").await;
    let everyone = everyone_role(&pool, fx.guild).await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    subscribe(&mut ws, control).await;
    let url = format!(
        "{}/api/channels/{channel}/overrides/{everyone}",
        fx.server.url
    );
    fenced_at_commit(
        fx.guild,
        spawn_request(
            url,
            fx.owner_token.clone(),
            reqwest::Method::PUT,
            Some(json!({ "allow": 0, "deny": GuildPermissions::VIEW_CHANNEL.bits() })),
        ),
        assert_cut_off_before_control(&fx, &mut ws, channel, control),
    )
    .await;
}

#[sqlx::test]
async fn role_permission_edit_fences_at_commit(pool: PgPool) {
    let fx = fixture(&pool).await;
    let control = create_channel(&pool, fx.guild, "control").await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let everyone = everyone_role(&pool, fx.guild).await;
    // An override keeps the control channel visible when `@everyone` loses
    // VIEW_CHANNEL.
    set_override(
        &pool,
        control,
        everyone,
        GuildPermissions::VIEW_CHANNEL,
        GuildPermissions::empty(),
    )
    .await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    subscribe(&mut ws, control).await;
    let url = format!("{}/api/guilds/{}/roles/{everyone}", fx.server.url, fx.guild);
    fenced_at_commit(
        fx.guild,
        spawn_request(
            url,
            fx.owner_token.clone(),
            reqwest::Method::PATCH,
            Some(json!({ "permissions": GuildPermissions::SEND_MESSAGES.bits() })),
        ),
        assert_cut_off_before_control(&fx, &mut ws, channel, control),
    )
    .await;
}

/// Deleting the role that granted the channel. Regression guard: the bump
/// at this commit was in place before this window test existed, so it
/// passes without the changes it was added with.
#[sqlx::test]
async fn role_delete_fences_at_commit(pool: PgPool) {
    let fx = fixture(&pool).await;
    let p = private_channel(&pool, &fx).await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, p.private).await;
    subscribe(&mut ws, p.control).await;
    let url = format!("{}/api/guilds/{}/roles/{}", fx.server.url, fx.guild, p.role);
    fenced_at_commit(
        fx.guild,
        spawn_request(url, fx.owner_token.clone(), reqwest::Method::DELETE, None),
        assert_cut_off_before_control(&fx, &mut ws, p.private, p.control),
    )
    .await;
}

/// The member's own reaction removal takes a reaction role (and the private
/// channel it granted) away. Regression guard: the bump at this commit was
/// in place before this window test existed, so it passes without the
/// changes it was added with.
#[sqlx::test]
async fn reaction_role_removal_fences_at_commit(pool: PgPool) {
    let fx = fixture(&pool).await;
    let p = private_channel(&pool, &fx).await;
    sqlx::query("DELETE FROM guild_member_roles WHERE user_id = $1")
        .bind(fx.member)
        .execute(&pool)
        .await
        .unwrap();
    let everyone = everyone_role(&pool, fx.guild).await;
    sqlx::query("UPDATE guild_roles SET permissions = $2 WHERE id = $1")
        .bind(everyone)
        .bind((member_perms() | GuildPermissions::ADD_REACTIONS).to_db())
        .execute(&pool)
        .await
        .unwrap();
    let msg = super::helpers::insert_message(&pool, p.control, fx.owner, "pick a role").await;
    sqlx::query(
        "INSERT INTO reaction_role_bindings (guild_id, channel_id, message_id, emoji, role_id, mode)
         VALUES ($1, $2, $3, '🎨', $4, 'toggle')",
    )
    .bind(fx.guild)
    .bind(p.control)
    .bind(msg)
    .bind(p.role)
    .execute(&pool)
    .await
    .unwrap();
    let reactions = format!("/api/channels/{}/messages/{msg}/reactions", p.control);
    request_as(
        &fx,
        &fx.member_token,
        reqwest::Method::PUT,
        &reactions,
        Some(json!({ "emoji": "🎨" })),
    )
    .await;

    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, p.private).await;
    subscribe(&mut ws, p.control).await;
    assert_receives(&fx, &mut ws, p.private).await;
    let url = format!("{}{reactions}/🎨", fx.server.url);
    fenced_at_commit(
        fx.member,
        spawn_request(url, fx.member_token.clone(), reqwest::Method::DELETE, None),
        assert_cut_off_before_control(&fx, &mut ws, p.private, p.control),
    )
    .await;
}

/// An event of the channel is already queued for the socket (its write is
/// held) when the channel is deleted: released while the delete request is
/// paused right after its bump, it is not written.
#[sqlx::test]
async fn channel_delete_fences_at_commit(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "doomed").await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    assert_receives(&fx, &mut ws, channel).await;

    let held = vc_server::ws::test_hooks::pause_before_channel_write(fx.member);
    post_message(&fx, channel, "queued").await;
    held.reached.notified().await;
    let url = format!("{}/api/channels/{channel}", fx.server.url);
    fenced_at_commit(
        fx.guild,
        spawn_request(url, fx.owner_token.clone(), reqwest::Method::DELETE, None),
        async {
            held.release.notify_one();
            assert_none_of_type(&until_pong(&mut ws).await, "message_new");
        },
    )
    .await;
}

/// Server deletion: a queued channel event and an event of the server's own
/// feed, both released while the delete request is paused right after its
/// bump (before presence cleanup and voice), are not written.
#[sqlx::test]
async fn guild_delete_fences_before_presence_cleanup(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    assert_receives(&fx, &mut ws, channel).await;
    assert_feed_reaches(&fx, &mut ws).await;

    let held = vc_server::ws::test_hooks::pause_before_channel_write(fx.member);
    post_message(&fx, channel, "queued").await;
    held.reached.notified().await;
    let url = format!("{}/api/guilds/{}", fx.server.url, fx.guild);
    fenced_at_commit(
        fx.guild,
        spawn_request(url, fx.owner_token.clone(), reqwest::Method::DELETE, None),
        async {
            held.release.notify_one();
            assert_none_of_type(&until_pong(&mut ws).await, "message_new");
            assert_feed_cut_off(&fx, &mut ws).await;
        },
    )
    .await;
}

/// An event of the server's own feed (`guild:{id}`), as any member gets it.
fn feed_event(guild: Uuid) -> ServerEvent {
    ServerEvent::GuildEmojiUpdated {
        guild_id: guild,
        emojis: Vec::new(),
    }
}

async fn assert_feed_reaches(fx: &Fixture, ws: &mut WsClient) {
    vc_server::ws::broadcast_to_guild(&fx.app.state.redis, fx.guild, &feed_event(fx.guild))
        .await
        .expect("publish");
    next_ws_event(ws, "guild_emoji_updated", EVENT_TIMEOUT).await;
}

/// Publish a feed event; once the socket is about to write it, let it decide
/// and check that nothing of it was written.
async fn assert_feed_cut_off(fx: &Fixture, ws: &mut WsClient) {
    let held = vc_server::ws::test_hooks::pause_before_feed_write(fx.member);
    vc_server::ws::broadcast_to_guild(&fx.app.state.redis, fx.guild, &feed_event(fx.guild))
        .await
        .expect("publish");
    tokio::time::timeout(EVENT_TIMEOUT, held.reached.notified())
        .await
        .expect("the feed event did not reach the socket");
    held.release.notify_one();
    assert_none_of_type(&until_pong(ws).await, "guild_emoji_updated");
}

/// A kicked member stops getting the server's own feed at the commit, not
/// when the presence audience unsubscribes.
#[sqlx::test]
async fn kick_fences_the_server_feed_at_commit(pool: PgPool) {
    let fx = fixture(&pool).await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    assert_feed_reaches(&fx, &mut ws).await;
    let url = format!(
        "{}/api/guilds/{}/members/{}",
        fx.server.url, fx.guild, fx.member
    );
    fenced_at_commit(
        fx.member,
        spawn_request(url, fx.owner_token.clone(), reqwest::Method::DELETE, None),
        assert_feed_cut_off(&fx, &mut ws),
    )
    .await;
}

/// Server deletion by a system admin: the same fence as the owner's.
#[sqlx::test]
async fn admin_guild_delete_fences_at_commit(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let admin_token = create_elevated_session(&pool, &fx.app.config, admin).await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    assert_receives(&fx, &mut ws, channel).await;
    assert_feed_reaches(&fx, &mut ws).await;

    let held = vc_server::ws::test_hooks::pause_before_channel_write(fx.member);
    post_message(&fx, channel, "queued").await;
    held.reached.notified().await;
    let url = format!("{}/api/admin/guilds/{}", fx.server.url, fx.guild);
    fenced_at_commit(
        fx.guild,
        spawn_request(url, admin_token, reqwest::Method::DELETE, None),
        async {
            held.release.notify_one();
            assert_none_of_type(&until_pong(&mut ws).await, "message_new");
            assert_feed_cut_off(&fx, &mut ws).await;
        },
    )
    .await;
}

/// Being given a role can take a channel away (an override that denies it
/// to that role).
#[sqlx::test]
async fn role_assignment_fences_at_commit(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let control = create_channel(&pool, fx.guild, "control").await;
    let role = create_role(&pool, fx.guild, "muted").await;
    set_override(
        &pool,
        channel,
        role,
        GuildPermissions::empty(),
        GuildPermissions::VIEW_CHANNEL,
    )
    .await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    subscribe(&mut ws, control).await;
    assert_receives(&fx, &mut ws, channel).await;
    let url = format!(
        "{}/api/guilds/{}/members/{}/roles/{role}",
        fx.server.url, fx.guild, fx.member
    );
    fenced_at_commit(
        fx.member,
        spawn_request(url, fx.owner_token.clone(), reqwest::Method::POST, None),
        assert_cut_off_before_control(&fx, &mut ws, channel, control),
    )
    .await;
}

/// Deleting the override that granted the channel.
#[sqlx::test]
async fn override_delete_fences_at_commit(pool: PgPool) {
    let fx = fixture(&pool).await;
    let p = private_channel(&pool, &fx).await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, p.private).await;
    subscribe(&mut ws, p.control).await;
    assert_receives(&fx, &mut ws, p.private).await;
    let url = format!(
        "{}/api/channels/{}/overrides/{}",
        fx.server.url, p.private, p.role
    );
    fenced_at_commit(
        fx.guild,
        spawn_request(url, fx.owner_token.clone(), reqwest::Method::DELETE, None),
        assert_cut_off_before_control(&fx, &mut ws, p.private, p.control),
    )
    .await;
}

/// Deleting an account: nothing more is written to its sockets from the
/// commit on (its sessions end with it; the sockets close afterwards).
#[sqlx::test]
async fn account_deletion_fences_at_commit(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let admin_token = create_elevated_session(&pool, &fx.app.config, admin).await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    assert_receives(&fx, &mut ws, channel).await;

    let held = vc_server::ws::test_hooks::pause_before_channel_write(fx.member);
    post_message(&fx, channel, "queued").await;
    held.reached.notified().await;
    let url = format!("{}/api/admin/users/{}", fx.server.url, fx.member);
    fenced_at_commit(
        fx.member,
        spawn_request(url, admin_token, reqwest::Method::DELETE, None),
        async {
            held.release.notify_one();
            assert_none_of_type(&until_pong_or_end(&mut ws).await, "message_new");
        },
    )
    .await;
}

/// Removing a bot from a server takes its roles there away: written like
/// every other role change (the bump follows the commit with nothing in
/// between).
#[sqlx::test]
async fn bot_uninstall_fences_at_commit(pool: PgPool) {
    let fx = fixture(&pool).await;
    let role = create_role(&pool, fx.guild, "helpers").await;
    let (app_id, bot, _token) = super::helpers::create_bot_application(&pool, fx.owner).await;
    super::helpers::install_bot_in_guild(&pool, fx.guild, app_id, fx.owner).await;
    assign_role(&pool, fx.guild, bot, role).await;
    let url = format!("{}/api/guilds/{}/bots/{bot}", fx.server.url, fx.guild);
    fenced_at_commit(
        bot,
        spawn_request(url, fx.owner_token.clone(), reqwest::Method::DELETE, None),
        async {
            let roles: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM guild_member_roles WHERE user_id = $1")
                    .bind(bot)
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(roles, 0, "paused before the uninstall committed");
        },
    )
    .await;
}

/// A button of a bot that cannot see the channel (any more): the click is
/// answered with `BOT_NOT_ALLOWED_IN_CHANNEL`, like a slash command; while
/// the bot can see the channel there is no such error.
#[sqlx::test]
async fn component_click_for_a_bot_without_channel_access_is_refused(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let everyone = everyone_role(&pool, fx.guild).await;
    let (app_id, bot, _token) = super::helpers::create_bot_application(&pool, fx.owner).await;
    super::helpers::install_bot_in_guild(&pool, fx.guild, app_id, fx.owner).await;
    let message = super::helpers::insert_message(&pool, channel, bot, "pick one").await;
    sqlx::query("UPDATE messages SET components = $2 WHERE id = $1")
        .bind(message)
        .bind(json!([{ "components": [
            { "type": "button", "style": "primary", "label": "Go", "custom_id": "go" }
        ] }]))
        .execute(&pool)
        .await
        .unwrap();
    let click = json!({
        "type": "component_interaction",
        "message_id": message,
        "custom_id": "go",
        "values": [],
    });

    let mut ws = connect_ready(&fx.server, &fx.owner_token).await;
    send(&mut ws, click.clone()).await;
    assert_none_of_type(&until_pong(&mut ws).await, "error");

    // The channel is hidden from everyone without a role; the owner still
    // sees it, the bot does not.
    set_override(
        &pool,
        channel,
        everyone,
        GuildPermissions::empty(),
        GuildPermissions::VIEW_CHANNEL,
    )
    .await;
    send(&mut ws, click).await;
    let error = next_ws_event(&mut ws, "error", EVENT_TIMEOUT).await;
    assert_eq!(error["code"], "BOT_NOT_ALLOWED_IN_CHANNEL");
}

/// A ban: nothing more is written to the banned account's sockets from the
/// commit on (its sessions end with the ban; the sockets close afterwards).
#[sqlx::test]
async fn ban_fences_at_commit(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let admin_token = create_elevated_session(&pool, &fx.app.config, admin).await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    assert_receives(&fx, &mut ws, channel).await;

    let held = vc_server::ws::test_hooks::pause_before_channel_write(fx.member);
    post_message(&fx, channel, "queued").await;
    held.reached.notified().await;
    let url = format!("{}/api/admin/users/{}/ban", fx.server.url, fx.member);
    fenced_at_commit(
        fx.member,
        spawn_request(
            url,
            admin_token,
            reqwest::Method::POST,
            Some(json!({ "reason": "test" })),
        ),
        async {
            held.release.notify_one();
            assert_none_of_type(&until_pong_or_end(&mut ws).await, "message_new");
        },
    )
    .await;
}

#[sqlx::test]
async fn group_dm_leave_fences_at_commit(pool: PgPool) {
    let fx = fixture(&pool).await;
    let dm = dm_control(&pool, &fx).await;
    let control = create_channel(&pool, fx.guild, "control").await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, dm).await;
    subscribe(&mut ws, control).await;
    let url = format!("{}/api/dm/{dm}/leave", fx.server.url);
    fenced_at_commit(
        fx.member,
        spawn_request(url, fx.member_token.clone(), reqwest::Method::POST, None),
        assert_cut_off_before_control(&fx, &mut ws, dm, control),
    )
    .await;
}

/// De-elevation: an admin event published while the request is paused right
/// after its bump (before the cache is updated) is not written.
#[sqlx::test]
async fn de_elevation_fences_before_cache_update(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let server = spawn_test_server(app.router.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let token = create_elevated_session(&pool, &app.config, admin).await;
    vc_server::ws::test_hooks::disable_access_wake(admin);
    let mut ws = connect_ready(&server, &token).await;
    send(&mut ws, json!({ "type": "admin_subscribe" })).await;
    // The subscribe has no ack: the ping after it is answered once it ran.
    until_pong(&mut ws).await;
    assert!(admin_event_arrives(&app, &mut ws, admin).await);

    let url = format!("{}/api/admin/elevate", server.url);
    fenced_at_commit(
        admin,
        spawn_request(url, token.clone(), reqwest::Method::DELETE, None),
        async {
            assert!(
                !admin_event_arrives(&app, &mut ws, admin).await,
                "admin event written after the de-elevation committed"
            );
        },
    )
    .await;
}

/// The admin stream is fenced like a channel. An unrelated change to the
/// admin's account moves its epoch, and the re-check that the next admin
/// event needs fails (database trouble): the event is dropped, but the
/// subscription is not ended by a failed read — the drop is recorded, and
/// once the check works again the socket closes with 1011 `RESYNC` so the
/// client reconnects and subscribes again.
#[sqlx::test]
async fn failed_admin_recheck_asks_for_resync(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let server = spawn_test_server(app.router.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let token = create_elevated_session(&pool, &app.config, admin).await;
    vc_server::ws::test_hooks::disable_access_wake(admin);
    let mut ws = connect_ready(&server, &token).await;
    send(&mut ws, json!({ "type": "admin_subscribe" })).await;
    until_pong(&mut ws).await;
    assert!(admin_event_arrives(&app, &mut ws, admin).await);

    vc_server::ws::test_hooks::fail_access_reads(admin, 1);
    user_bumped(Uuid::new_v4(), admin).await;
    assert!(
        !admin_event_arrives(&app, &mut ws, admin).await,
        "written although its check failed"
    );
    let (_, code, reason) = until_close(&mut ws).await;
    assert_eq!((code, reason.as_str()), (1011, "RESYNC"));
}

/// An admin event that needs a re-check (the account's epoch moved for an
/// unrelated reason) is written once the re-check confirms the elevation:
/// the subscription survives.
#[sqlx::test]
async fn admin_events_survive_an_unrelated_change(pool: PgPool) {
    let app = TestApp::with_pool(pool.clone()).await;
    let server = spawn_test_server(app.router.clone()).await;
    let (admin, _) = create_test_user(&pool).await;
    make_admin(&pool, admin).await;
    let token = create_elevated_session(&pool, &app.config, admin).await;
    vc_server::ws::test_hooks::disable_access_wake(admin);
    let mut ws = connect_ready(&server, &token).await;
    send(&mut ws, json!({ "type": "admin_subscribe" })).await;
    until_pong(&mut ws).await;

    user_bumped(Uuid::new_v4(), admin).await;
    assert!(admin_event_arrives(&app, &mut ws, admin).await);
    assert!(admin_event_arrives(&app, &mut ws, admin).await);
}

/// Publish `event` on `user`'s own feed, then a marker through the same
/// connection (the socket's forwarder handles them in that order, and one
/// socket's frames keep their order). Returns whether a frame matching
/// `is_it` was written before the marker.
async fn own_feed_event_arrives(
    app: &TestApp,
    ws: &mut WsClient,
    user: Uuid,
    event: &ServerEvent,
    is_it: impl Fn(&Value) -> bool,
) -> bool {
    use futures::StreamExt;
    vc_server::ws::broadcast_to_user(&app.state.redis, user, event)
        .await
        .expect("publish");
    let marker = Uuid::new_v4();
    vc_server::ws::broadcast_to_user(
        &app.state.redis,
        user,
        &ServerEvent::Unsubscribed { channel_id: marker },
    )
    .await
    .expect("publish marker");
    let mut arrived = false;
    let wait = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    let v: Value = serde_json::from_str(&text).unwrap();
                    if is_it(&v) {
                        arrived = true;
                    }
                    if v["type"] == "unsubscribed" && v["channel_id"] == marker.to_string() {
                        return;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended before the marker: {other:?}"),
            }
        }
    };
    tokio::time::timeout(EVENT_TIMEOUT, wait)
        .await
        .expect("no marker");
    arrived
}

/// A bot's answer to the user's command in `channel`, as the bot gateway
/// publishes it on the user's own feed. Returns whether it was written.
async fn bot_answer_arrives(fx: &Fixture, ws: &mut WsClient, channel: Uuid) -> bool {
    let interaction = Uuid::new_v4();
    let answer = ServerEvent::CommandResponse {
        interaction_id: interaction,
        content: "what was said in the channel".into(),
        command_name: "recap".into(),
        bot_name: "Recap".into(),
        channel_id: channel,
        ephemeral: true,
    };
    own_feed_event_arrives(&fx.app, ws, fx.member, &answer, |v| {
        v["type"] == "command_response" && v["interaction_id"] == interaction.to_string()
    })
    .await
}

/// A bot's answer to a command belongs to the channel the command was sent
/// in, although it travels on the user's own feed: it is written while the
/// user may view that channel — whether or not this socket ever subscribed
/// to it — and not once that access is gone, from the commit on.
#[sqlx::test]
async fn bot_answer_follows_channel_access(pool: PgPool) {
    let fx = fixture(&pool).await;
    let p = private_channel(&pool, &fx).await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    // Never subscribed on this socket: a decision of its own.
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    assert!(bot_answer_arrives(&fx, &mut ws, p.private).await);
    // Subscribed: decided like the channel's own events.
    let mut subscribed = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut subscribed, p.private).await;
    assert!(bot_answer_arrives(&fx, &mut subscribed, p.private).await);

    let url = format!(
        "{}/api/guilds/{}/members/{}/roles/{}",
        fx.server.url, fx.guild, fx.member, p.role
    );
    fenced_at_commit(
        fx.member,
        spawn_request(url, fx.owner_token.clone(), reqwest::Method::DELETE, None),
        async {
            assert!(
                !bot_answer_arrives(&fx, &mut ws, p.private).await,
                "answer written after access was lost (never subscribed)"
            );
            assert!(
                !bot_answer_arrives(&fx, &mut subscribed, p.private).await,
                "answer written after access was lost (subscribed)"
            );
        },
    )
    .await;
    // A channel the user can still see keeps working.
    assert!(bot_answer_arrives(&fx, &mut ws, p.control).await);
    assert!(!bot_answer_arrives(&fx, &mut ws, p.private).await);
}

/// An event reminder names a server's event: it is written only while the
/// user is a member of that server.
#[sqlx::test]
async fn event_reminder_follows_membership(pool: PgPool) {
    let fx = fixture(&pool).await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    let reminder = ServerEvent::GuildEventReminder {
        guild_id: fx.guild,
        event_id: Uuid::new_v4(),
        name: "Game night".into(),
    };
    let is_reminder = |v: &Value| v["type"] == "guild_event_reminder";
    assert!(own_feed_event_arrives(&fx.app, &mut ws, fx.member, &reminder, is_reminder).await);

    owner_request(
        &fx,
        reqwest::Method::DELETE,
        &format!("/api/guilds/{}/members/{}", fx.guild, fx.member),
        None,
    )
    .await;
    assert!(!own_feed_event_arrives(&fx.app, &mut ws, fx.member, &reminder, is_reminder).await);
}

/// A bot gateway socket is an open socket like any other for a shutdown: it
/// is counted, gets Close 1012 at the signal and is gone when `serve`
/// returns.
#[sqlx::test]
async fn shutdown_closes_bot_gateway_sockets(pool: PgPool) {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let fx = fixture(&pool).await;
    let (app_id, _bot, bot_token) = super::helpers::create_bot_application(&pool, fx.owner).await;
    // The gateway verifies the token against a password hash.
    let token_hash = vc_server::auth::hash_password(&bot_token).expect("hash the bot token");
    sqlx::query("UPDATE bot_applications SET token_hash = $2 WHERE id = $1")
        .bind(app_id)
        .bind(token_hash)
        .execute(&pool)
        .await
        .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (signal_tx, signal_rx) = tokio::sync::oneshot::channel::<()>();
    let drain = vc_server::shutdown::SocketDrain::from_state(&fx.app.state);
    let serving = tokio::spawn(vc_server::shutdown::serve(
        listener,
        fx.app.router.clone(),
        drain,
        async move {
            let _ = signal_rx.await;
        },
    ));

    let mut request = format!("ws://{addr}/api/gateway/bot")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert("Authorization", format!("Bot {bot_token}").parse().unwrap());
    let (mut bot_ws, _) = tokio_tungstenite::connect_async(request)
        .await
        .expect("bot gateway connect");
    let tracker = fx.app.state.ws_connections.clone();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while tracker.open_sockets() != 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the bot socket is not counted as open"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let signalled = tokio::time::Instant::now();
    signal_tx.send(()).unwrap();
    let (_, code, reason) = until_close(&mut bot_ws).await;
    assert_eq!((code, reason.as_str()), (1012, "SERVER_RESTART"));
    assert!(
        signalled.elapsed() < Duration::from_secs(2),
        "close took {:?}",
        signalled.elapsed()
    );
    let served = tokio::time::timeout(Duration::from_secs(3), serving)
        .await
        .expect("serve waited although every socket was closed");
    served.expect("serve task").expect("serve");
    assert_eq!(tracker.open_sockets(), 0);
}

/// A channel deleted while one of its events is queued: the
/// revalidation finds it gone (not "allowed by default" once its overrides
/// cascaded away), and the event is not written.
#[sqlx::test]
async fn deleted_channel_is_not_allowed(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "doomed").await;
    let control = create_channel(&pool, fx.guild, "control").await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    subscribe(&mut ws, control).await;

    let pause = vc_server::ws::test_hooks::pause_before_channel_write(fx.member);
    post_message(&fx, channel, "queued").await;
    pause.reached.notified().await;
    owner_request(
        &fx,
        reqwest::Method::DELETE,
        &format!("/api/channels/{channel}"),
        None,
    )
    .await;
    pause.release.notify_one();
    post_message(&fx, control, "control").await;
    let ev = next_message(&mut ws).await;
    assert_eq!(
        ev["message"]["content"], "control",
        "deleted channel's event written: {ev}"
    );
}

/// Voice room content queued for a peer that is removed before the
/// frame is written is not written; `voice_removed` still is.
#[sqlx::test]
async fn queued_voice_content_is_not_written_after_removal(pool: PgPool) {
    let fx = fixture(&pool).await;
    let voice = create_voice_channel(&pool, fx.guild, "voice").await;
    let mut member_ws = connect_ready(&fx.server, &fx.member_token).await;
    join_voice(&mut member_ws, voice).await;

    let pause = vc_server::ws::test_hooks::pause_before_channel_write(fx.member);
    let mut owner_ws = connect_ready(&fx.server, &fx.owner_token).await;
    // The member's socket gets `voice_user_joined` for the owner: held.
    send(
        &mut owner_ws,
        json!({ "type": "voice_join", "channel_id": voice }),
    )
    .await;
    pause.reached.notified().await;
    owner_request(
        &fx,
        reqwest::Method::DELETE,
        &format!("/api/guilds/{}/members/{}", fx.guild, fx.member),
        None,
    )
    .await;
    pause.release.notify_one();

    let removed = voice_removed_without(&mut member_ws, "voice_user_joined").await;
    assert_eq!(removed["reason"], "kicked");
}

/// Read until `voice_removed`; no event of type `forbidden` may come first.
async fn voice_removed_without(ws: &mut WsClient, forbidden: &str) -> Value {
    use futures::StreamExt;
    let wait = async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Text(text))) => {
                    let v: Value = serde_json::from_str(&text).unwrap();
                    assert_ne!(v["type"], forbidden, "room content on revoked access");
                    if v["type"] == "voice_removed" {
                        return v;
                    }
                }
                Some(Ok(_)) => {}
                other => panic!("socket ended: {other:?}"),
            }
        }
    };
    tokio::time::timeout(EVENT_TIMEOUT, wait)
        .await
        .expect("voice_removed")
}

/// The window itself: the kick has committed and bumped, the
/// request is paused there — the peer is **still in the room** (nothing has
/// removed it yet). Room content that was queued before, and room content
/// produced at that moment, is not written: the socket's authorization for
/// the room is checked against the epochs when each frame is written, not
/// only whether it still owns the peer.
#[sqlx::test]
async fn voice_content_is_fenced_while_the_kick_is_still_cleaning_up(pool: PgPool) {
    let fx = fixture(&pool).await;
    let voice = create_voice_channel(&pool, fx.guild, "voice").await;
    vc_server::ws::test_hooks::disable_access_wake(fx.member);
    let mut member_ws = connect_ready(&fx.server, &fx.member_token).await;
    join_voice(&mut member_ws, voice).await;
    let mut owner_ws = connect_ready(&fx.server, &fx.owner_token).await;

    // Queued before the kick: `voice_user_joined` for the owner, held.
    let held = vc_server::ws::test_hooks::pause_before_channel_write(fx.member);
    send(
        &mut owner_ws,
        json!({ "type": "voice_join", "channel_id": voice }),
    )
    .await;
    held.reached.notified().await;
    next_ws_event(&mut owner_ws, "voice_room_state", EVENT_TIMEOUT).await;

    let url = format!(
        "{}/api/guilds/{}/members/{}",
        fx.server.url, fx.guild, fx.member
    );
    fenced_at_commit(
        fx.member,
        spawn_request(url, fx.owner_token.clone(), reqwest::Method::DELETE, None),
        async {
            assert!(
                in_room(&fx, voice, fx.member).await,
                "the window under test: bumped, peer not removed yet"
            );
            held.release.notify_one();
            assert_none_of_type(&until_pong(&mut member_ws).await, "voice_user_joined");
            // Produced now, while the request is still paused: the owner
            // mutes; the broadcast goes to every peer in the room.
            if in_room(&fx, voice, fx.member).await {
                let held = vc_server::ws::test_hooks::pause_before_channel_write(fx.member);
                send(
                    &mut owner_ws,
                    json!({ "type": "voice_mute", "channel_id": voice }),
                )
                .await;
                let reached =
                    tokio::time::timeout(Duration::from_millis(200), held.reached.notified()).await;
                if reached.is_ok() {
                    held.release.notify_one();
                }
            }
            assert_none_of_type(&until_pong(&mut member_ws).await, "voice_user_muted");
        },
    )
    .await;

    // The member is told once (by the request, or by its own socket if that
    // was faster) and is out of the room.
    let removed = voice_removed_without(&mut member_ws, "voice_user_muted").await;
    assert!(
        removed["reason"] == "kicked" || removed["reason"] == "permission_lost",
        "{removed}"
    );
    assert!(!in_room(&fx, voice, fx.member).await);
}

/// A refused `subscribe` is remembered; when access is granted
/// later, the channel's events arrive without a new `subscribe`.
#[sqlx::test]
async fn refused_subscribe_comes_back_with_access(pool: PgPool) {
    let fx = fixture(&pool).await;
    let p = private_channel(&pool, &fx).await;
    remove_role(&fx, p.role).await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    send(
        &mut ws,
        json!({ "type": "subscribe", "channel_id": p.private }),
    )
    .await;
    let err = next_ws_event(&mut ws, "error", EVENT_TIMEOUT).await;
    assert_eq!(err["code"], "FORBIDDEN");

    grant_role(&fx, p.role).await;
    post_message(&fx, p.private, "now visible").await;
    assert_eq!(
        next_message(&mut ws).await["message"]["content"],
        "now visible"
    );
}

/// A **forced** revalidation (the backstop) fails although no
/// epoch moved. From that failure until a revalidation succeeds the scopes
/// are failing: the message published meanwhile is dropped, the drop is
/// recorded, and after the recovery the socket closes with 1011 `RESYNC` so
/// the client catches up.
#[sqlx::test]
async fn failed_backstop_without_a_change_asks_for_resync(pool: PgPool) {
    let mut config = Config::default_for_test();
    config.session_recheck_secs = 1;
    let fx = fixture_with_config(&pool, config).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let mut ws = connect_ready(&fx.server, &fx.member_token).await;
    subscribe(&mut ws, channel).await;
    assert_receives(&fx, &mut ws, channel).await;

    // The next backstop read and its first two retries fail (250 ms, 500 ms
    // later); the third retry (1 s after that) succeeds.
    vc_server::ws::test_hooks::count_access_reads(fx.member);
    vc_server::ws::test_hooks::fail_access_reads(fx.member, 3);
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while vc_server::ws::test_hooks::access_reads(fx.member).0 < 2 {
        assert!(tokio::time::Instant::now() < deadline, "no backstop");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Failing since the first read, for another second at least.
    post_message(&fx, channel, "while failing").await;

    let (events, code, reason) = until_close(&mut ws).await;
    assert_none_of_type(&events, "message_new");
    assert_eq!((code, reason.as_str()), (1011, "RESYNC"));
}

/// The shutdown clock starts at the signal and its first action reaches the
/// sockets: a voice departure that stalls, a socket parked in a slow
/// operation, a socket still in its setup and an HTTP request whose handler
/// does not return delay neither the close frames (1012) nor the return of
/// `serve`; the handler still running near the bound is cancelled (503).
#[sqlx::test]
async fn shutdown_is_bounded_from_the_signal(pool: PgPool) {
    let fx = fixture(&pool).await;
    let channel = create_channel(&pool, fx.guild, "general").await;
    let voice = create_voice_channel(&pool, fx.guild, "voice").await;
    let (other, _) = create_test_user(&pool).await;
    add_guild_member(&pool, fx.guild, other).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (signal_tx, signal_rx) = tokio::sync::oneshot::channel::<()>();
    let drain = vc_server::shutdown::SocketDrain::from_state(&fx.app.state);
    let serving = tokio::spawn(vc_server::shutdown::serve(
        listener,
        fx.app.router.clone(),
        drain,
        async move {
            let _ = signal_rx.await;
        },
    ));
    let server = TestServer::for_addr(addr);

    // A socket in a voice room whose departure will stall.
    let mut in_voice = connect_ready(&server, &fx.owner_token).await;
    join_voice(&mut in_voice, voice).await;
    let stalled_leave = vc_server::ws::test_hooks::pause_voice_leave(fx.owner);
    // A socket parked inside a `subscribe` (after its permission check).
    let mut parked = connect_ready(&server, &fx.member_token).await;
    let park = vc_server::ws::test_hooks::pause_subscribe_after_check(fx.member);
    send(
        &mut parked,
        json!({ "type": "subscribe", "channel_id": channel }),
    )
    .await;
    park.reached.notified().await;
    // A socket that is still being set up (stopped between its reads and
    // its subscriptions).
    let (late, _) = create_test_user(&pool).await;
    let setup = vc_server::ws::test_hooks::pause_after_audience_read(late);
    let mut in_setup = ws_connect(&server, &generate_access_token(&fx.app.config, late)).await;
    setup.reached.notified().await;
    // An HTTP request held right after its commit.
    let hold = vc_server::ws::test_hooks::pause_after_access_bump(other);
    let owner_token = fx.owner_token.clone();
    let kick = format!("http://{addr}/api/guilds/{}/members/{other}", fx.guild);
    let held = tokio::spawn(async move {
        reqwest::Client::new()
            .delete(kick)
            .bearer_auth(owner_token)
            .send()
            .await
            .map(|response| response.status().as_u16())
    });
    hold.reached.notified().await;

    let signalled = tokio::time::Instant::now();
    signal_tx.send(()).unwrap();
    for ws in [&mut parked, &mut in_voice, &mut in_setup] {
        let (_, code, _) = until_close(ws).await;
        assert_eq!(code, 1012);
        assert!(
            signalled.elapsed() < Duration::from_secs(2),
            "close took {:?}",
            signalled.elapsed()
        );
    }
    let bound = vc_server::shutdown::SHUTDOWN_DEADLINE;
    let served = tokio::time::timeout(bound + Duration::from_millis(500), serving)
        .await
        .expect("serve did not return within its bound");
    served.expect("serve task").expect("serve");
    assert!(
        signalled.elapsed() <= bound + Duration::from_millis(500),
        "serve returned after {:?}",
        signalled.elapsed()
    );
    // The held handler was cancelled, not left running: its request ended
    // without anyone releasing it.
    let status = tokio::time::timeout(Duration::from_secs(1), held)
        .await
        .expect("the held request is still running after the bound")
        .expect("request task");
    assert!(
        !matches!(status, Ok(204)),
        "the held handler ran to its end: {status:?}"
    );
    stalled_leave.release.notify_one();
    hold.release.notify_one();
    park.release.notify_one();
    setup.release.notify_one();
}
