//! Notice delivery: security events become coalesced messages in each
//! recipient's Kaiku DM, with a `t=security` push (contract C28, B.5).
//!
//! Delivery is an outbox (DC11): `security_events.delivered_at` is null
//! until the event's notices exist. [`spawn_delivery`] runs right after the
//! recording transaction commits; the minute sweep ([`deliver_pending`])
//! re-drives anything left over (a crash, a CLI action). Each event is
//! delivered under its own row lock (`FOR UPDATE SKIP LOCKED`), so a
//! concurrent sweep never delivers it twice.
//!
//! A notice is pushed at most once per [`PUSH_INTERVAL_SECS`]; an update
//! inside that interval is held back and sent once afterwards by the sweep
//! ([`push_due_follow_ups`]) with the count at that moment.

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::PgConnection;
use uuid::Uuid;

use super::push::SecurityPush;
use super::queries::{events_of_notices, EventRow};
use super::types::{EventType, SecurityEvent, Severity};
use crate::api::AppState;
use crate::push::FollowUpBatch;
use crate::system_account::{kaiku_dm_created_tx, SYSTEM_USER_ID};
use crate::ws::{broadcast_to_user, ServerEvent};

/// Events within this window of a notice's first event update that notice.
pub const COALESCE_WINDOW_SECS: i64 = 600;
/// At most one push per notice per this many seconds while it is updated.
pub const PUSH_INTERVAL_SECS: i64 = 60;
/// A notice carries at most this many events (newest first).
pub const MAX_NOTICE_EVENTS: usize = 50;

/// Who receives a notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recipient {
    pub user_id: Uuid,
    pub role: RecipientRole,
}

/// Why a recipient gets the notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecipientRole {
    /// The account's own notice.
    Subject,
    /// A copy for an admin (high severity).
    Admin,
    /// A copy for the confirmed recovery contact (high severity, L1b).
    Contact,
}

/// `SecurityNotice.subject` (C28).
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct NoticeSubject {
    pub user_id: Uuid,
    pub username: String,
    pub display_name: String,
}

/// `SecurityNotice` (C28): one coalesced notice as one reader sees it.
#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct SecurityNotice {
    pub notice_id: Uuid,
    pub subject: NoticeSubject,
    pub event_type: String,
    /// `high` or `normal`.
    pub severity: String,
    pub count: i32,
    pub first_at: DateTime<Utc>,
    pub last_at: DateTime<Utc>,
    /// Newest first, at most 50.
    pub events: Vec<SecurityEvent>,
    pub events_truncated: bool,
}

/// The recipients of an event on `subject_id`.
///
/// The subject's own copy; for `high` the confirmed recovery contact and
/// every admin other than the subject; the contact events also to the
/// contacts they name. Never the system account, never twice. Sorted by
/// user id: a delivery takes each recipient's Kaiku DM lock in this order,
/// so two deliveries (two admins' events, each the other's copy) never wait
/// for each other in a cycle.
pub async fn recipients(
    conn: &mut PgConnection,
    subject_id: Uuid,
    severity: Severity,
    event_type: Option<EventType>,
    details: &serde_json::Value,
) -> sqlx::Result<Vec<Recipient>> {
    let mut out = Vec::new();
    if !crate::system_account::is_system_user(subject_id) {
        out.push(Recipient {
            user_id: subject_id,
            role: RecipientRole::Subject,
        });
    }
    // The confirmed recovery contact gets high notices (Part C); the
    // contact events also go to the contact they name (C28).
    let mut contacts: Vec<Uuid> = Vec::new();
    if severity == Severity::High {
        let confirmed: Option<Uuid> = sqlx::query_scalar(
            "SELECT recovery_contact_id FROM users
              WHERE id = $1 AND recovery_contact_confirmed_at IS NOT NULL",
        )
        .bind(subject_id)
        .fetch_optional(&mut *conn)
        .await?
        .flatten();
        contacts.extend(confirmed);
    }
    if matches!(
        event_type,
        Some(
            EventType::RecoveryContactNamed
                | EventType::RecoveryContactConfirmed
                | EventType::RecoveryContactChanged
        )
    ) {
        for key in ["contact_user_id", "previous_contact_user_id"] {
            if let Some(id) = details[key].as_str().and_then(|s| s.parse::<Uuid>().ok()) {
                contacts.push(id);
            }
        }
    }
    for c in contacts {
        if c != subject_id
            && !crate::system_account::is_system_user(c)
            && !out.iter().any(|r| r.user_id == c)
        {
            out.push(Recipient {
                user_id: c,
                role: RecipientRole::Contact,
            });
        }
    }
    if severity == Severity::High {
        let admins: Vec<Uuid> = sqlx::query_scalar(
            "SELECT sa.user_id FROM system_admins sa
               JOIN users u ON u.id = sa.user_id
              WHERE sa.user_id <> $1 AND NOT u.is_system
              ORDER BY sa.user_id",
        )
        .bind(subject_id)
        .fetch_all(&mut *conn)
        .await?;
        for user_id in admins {
            if !out.iter().any(|r| r.user_id == user_id) {
                out.push(Recipient {
                    user_id,
                    role: RecipientRole::Admin,
                });
            }
        }
    }
    out.sort_by_key(|r| r.user_id);
    Ok(out)
}

/// What one delivery did for one recipient (acted on after commit).
#[derive(Debug)]
struct Outcome {
    recipient: Uuid,
    channel_id: Uuid,
    message_id: Uuid,
    notice_id: Uuid,
    created_message: bool,
    created_dm: bool,
    push: Option<SecurityPush>,
}

#[derive(sqlx::FromRow)]
struct PendingEvent {
    id: Uuid,
    subject_id: Uuid,
    event_type: String,
    actor_kind: String,
    actor_user_id: Option<Uuid>,
    created_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct NoticeRow {
    id: Uuid,
    message_id: Uuid,
    count: i32,
}

/// Deliver these events (idempotent: an event already delivered, or being
/// delivered by someone else, is skipped).
///
/// Each event is its own transaction; one that fails is logged and stays in
/// the outbox, the others are still delivered, and the first error is
/// returned at the end (so one bad event never holds back the sweep).
#[tracing::instrument(skip(state, event_ids), fields(count = event_ids.len()))]
pub async fn deliver(state: &AppState, event_ids: &[Uuid]) -> anyhow::Result<()> {
    deliver_then(state, event_ids, PushMode::Inline).await
}

/// How the pushes of a delivery are sent.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PushMode {
    /// After each event, in this task (the delivery itself runs in the
    /// background or in a test).
    Inline,
    /// Handed to a background task after the last event (the minute sweep,
    /// which must not wait for a push service).
    Detached,
}

async fn deliver_then(state: &AppState, event_ids: &[Uuid], mode: PushMode) -> anyhow::Result<()> {
    let mut ordered: Vec<(DateTime<Utc>, Uuid)> =
        sqlx::query_as("SELECT created_at, id FROM security_events WHERE id = ANY($1)")
            .bind(event_ids)
            .fetch_all(&state.db)
            .await?;
    ordered.sort();
    let mut first_err: Option<anyhow::Error> = None;
    let mut detached: Vec<(Uuid, SecurityPush)> = Vec::new();
    for (_, id) in ordered {
        match deliver_one(state, id).await {
            Ok(outcomes) => {
                let pushes = after_commit(state, outcomes).await;
                match mode {
                    PushMode::Inline => {
                        for (recipient, push) in pushes {
                            send_security_push(state, recipient, &push).await;
                        }
                    }
                    PushMode::Detached => detached.extend(pushes),
                }
            }
            Err(e) => {
                tracing::warn!(event_id = %id, error = %e, "notice delivery of one event failed");
                first_err.get_or_insert(e);
            }
        }
    }
    if !detached.is_empty() {
        spawn_bounded_sends(state, detached, None);
    }
    first_err.map_or(Ok(()), Err)
}

async fn deliver_one(state: &AppState, id: Uuid) -> anyhow::Result<Vec<Outcome>> {
    let mut tx = state.db.begin().await?;
    // The event's fields never change: read them without a lock to learn its
    // accounts, and lock those first (B.7 rule 1; key-share, the lock the
    // notice rows' foreign keys take anyway, in id order). A deletion locks
    // the account and then cascades into its events, so the delivery must
    // never hold the event while it waits for the account.
    let head: Option<(Uuid, String, String, serde_json::Value)> = sqlx::query_as(
        "SELECT subject_id, severity, event_type, details FROM security_events
          WHERE id = $1 AND delivered_at IS NULL",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((subject_id, severity, head_type, details)) = head else {
        tx.commit().await?;
        return Ok(Vec::new());
    };
    let severity = Severity::parse(&severity).unwrap_or(Severity::High);
    let recipients = recipients(
        &mut tx,
        subject_id,
        severity,
        EventType::parse(&head_type),
        &details,
    )
    .await?;
    let mut accounts: Vec<Uuid> = recipients.iter().map(|r| r.user_id).collect();
    accounts.push(subject_id);
    accounts.sort_unstable();
    accounts.dedup();
    sqlx::query("SELECT id FROM users WHERE id = ANY($1) ORDER BY id FOR KEY SHARE")
        .bind(&accounts)
        .execute(&mut *tx)
        .await?;
    let Some(ev) = sqlx::query_as::<_, PendingEvent>(
        "SELECT id, subject_id, event_type, actor_kind, actor_user_id, created_at
           FROM security_events
          WHERE id = $1 AND delivered_at IS NULL
          FOR UPDATE SKIP LOCKED",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        tx.commit().await?;
        return Ok(Vec::new());
    };
    let event_type = EventType::parse(&ev.event_type);
    let actor_id = match ev.actor_kind.as_str() {
        "admin" | "recovery_contact" => ev.actor_user_id,
        _ => None,
    };
    let mut outcomes = Vec::new();
    for r in recipients {
        let (channel_id, created_dm) = kaiku_dm_created_tx(&mut tx, r.user_id).await?;
        // Within the window around the notice's first event, both ways: an
        // event delivered late joins only a notice near its own time.
        let existing = sqlx::query_as::<_, NoticeRow>(
            "SELECT id, message_id, count FROM security_notices
              WHERE recipient_id = $1 AND subject_id = $2 AND event_type = $3
                AND first_at > $4 - make_interval(secs => $5)
                AND first_at < $4 + make_interval(secs => $5)
              ORDER BY first_at DESC
              LIMIT 1
              FOR UPDATE",
        )
        .bind(r.user_id)
        .bind(ev.subject_id)
        .bind(&ev.event_type)
        .bind(ev.created_at)
        .bind(COALESCE_WINDOW_SECS as f64)
        .fetch_optional(&mut *tx)
        .await?;
        let (notice_id, message_id, count, push_now, created_message) = if let Some(n) = existing {
            let count = n.count + 1;
            // Push now when the interval since the last push has passed,
            // decided on the database clock at this statement (the same clock
            // that sets `last_pushed_at` and serves `push_due_at`). A
            // held-back push becomes due when the interval has passed (an
            // earlier due time is kept); a push sent now carries the full
            // count and covers any held-back one.
            let push_now: bool = sqlx::query_scalar(
                "WITH d AS (
                     SELECT clock_timestamp() AS at,
                            (last_pushed_at IS NULL
                             OR last_pushed_at <= clock_timestamp() - make_interval(secs => $4))
                                AS push_now
                       FROM security_notices WHERE id = $1
                 )
                 UPDATE security_notices n
                    SET count = n.count + 1,
                        severity = CASE WHEN $2 = 'high' THEN 'high' ELSE n.severity END,
                        first_at = LEAST(n.first_at, $3),
                        last_at = GREATEST(n.last_at, $3),
                        last_pushed_at = CASE WHEN d.push_now THEN d.at ELSE n.last_pushed_at END,
                        push_due_at = CASE WHEN d.push_now THEN NULL
                                           ELSE COALESCE(n.push_due_at,
                                                         n.last_pushed_at + make_interval(secs => $4))
                                      END
                   FROM d
                  WHERE n.id = $1
              RETURNING d.push_now",
            )
            .bind(n.id)
            .bind(severity.as_str())
            .bind(ev.created_at)
            .bind(PUSH_INTERVAL_SECS as f64)
            .fetch_one(&mut *tx)
            .await?;
            sqlx::query("UPDATE messages SET content = $2, edited_at = NOW() WHERE id = $1")
                .bind(n.message_id)
                .bind(fallback_content(&ev.event_type, count))
                .execute(&mut *tx)
                .await?;
            (n.id, n.message_id, count, push_now, false)
        } else {
            let notice_id = Uuid::now_v7();
            let message_id = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO messages (id, channel_id, user_id, content, message_type)
                 VALUES ($1, $2, $3, $4, 'security')",
            )
            .bind(message_id)
            .bind(channel_id)
            .bind(SYSTEM_USER_ID)
            .bind(fallback_content(&ev.event_type, 1))
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "INSERT INTO security_notices
                    (id, recipient_id, subject_id, event_type, severity, channel_id, message_id,
                     count, first_at, last_at, last_pushed_at)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, 1, $8, $8, clock_timestamp())",
            )
            .bind(notice_id)
            .bind(r.user_id)
            .bind(ev.subject_id)
            .bind(&ev.event_type)
            .bind(severity.as_str())
            .bind(channel_id)
            .bind(message_id)
            .bind(ev.created_at)
            .execute(&mut *tx)
            .await?;
            (notice_id, message_id, 1, true, true)
        };
        sqlx::query(
            "INSERT INTO security_notice_events (notice_id, event_id) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
        )
        .bind(notice_id)
        .bind(ev.id)
        .execute(&mut *tx)
        .await?;
        let push = match (push_now, event_type) {
            (true, Some(event_type)) => Some(SecurityPush {
                notice_id,
                event_type,
                severity,
                count: u32::try_from(count).unwrap_or(u32::MAX),
                subject_id: ev.subject_id,
                actor_id,
            }),
            _ => None,
        };
        outcomes.push(Outcome {
            recipient: r.user_id,
            channel_id,
            message_id,
            notice_id,
            created_message,
            created_dm,
            push,
        });
    }
    // The moment the event joined its notices (statement time, not the
    // start of this transaction, which may have waited for the notice).
    sqlx::query("UPDATE security_events SET delivered_at = clock_timestamp() WHERE id = $1")
        .bind(ev.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(outcomes)
}

/// WebSocket hints after the delivery committed; returns the pushes to send.
/// Failures are logged; the notice itself is durable.
async fn after_commit(state: &AppState, outcomes: Vec<Outcome>) -> Vec<(Uuid, SecurityPush)> {
    let mut pushes = Vec::new();
    for o in outcomes {
        if o.created_dm {
            match crate::chat::dm::dm_list_entry_by_id(&state.db, o.recipient, o.channel_id).await {
                Ok(Some(entry)) => {
                    let event = ServerEvent::DmCreated {
                        channel: serde_json::to_value(&entry).unwrap_or_default(),
                    };
                    if let Err(e) = broadcast_to_user(&state.redis, o.recipient, &event).await {
                        tracing::warn!(error = %e, "notice: DmCreated hint failed");
                    }
                }
                Ok(None) => {}
                Err(e) => tracing::warn!(error = %e, "notice: loading the Kaiku DM failed"),
            }
        }
        let event = if o.created_message {
            message_event(state, o.recipient, o.channel_id, o.message_id).await
        } else {
            notice_for_reader(state, o.recipient, o.notice_id)
                .await
                .map(|notice| ServerEvent::SecurityNoticeUpdated {
                    channel_id: o.channel_id,
                    message_id: o.message_id,
                    security_notice: serde_json::to_value(&notice).unwrap_or_default(),
                })
        };
        if let Some(event) = event {
            if let Err(e) = broadcast_to_user(&state.redis, o.recipient, &event).await {
                tracing::warn!(error = %e, "notice: WebSocket hint failed");
            }
        }
        if let Some(push) = o.push {
            pushes.push((o.recipient, push));
        }
    }
    pushes
}

/// Send one security push to every subscription of `recipient`. A
/// subscription that refuses it, fails or times out leaves one WARN line
/// with the notice and the provider kind (never the address or the
/// payload); the push is not sent again.
async fn send_security_push(state: &AppState, recipient: Uuid, push: &SecurityPush) {
    match crate::push::deliver_with_report(&state.db, &state.push, recipient, push).await {
        Ok(report) if !report.failed_providers.is_empty() => tracing::warn!(
            notice_id = %push.notice_id,
            providers = ?report.failed_providers,
            "notice: security push not delivered"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(
            notice_id = %push.notice_id,
            error = %e,
            "notice: security push failed"
        ),
    }
}

/// Send `pushes` in a background task: [`FOLLOW_UP_PARALLEL`] recipients at
/// a time, each recipient's pushes one after another within
/// [`FOLLOW_UP_RECIPIENT_LIMIT`]. `batch` (the follow-up guard) is held
/// until the last send ended.
fn spawn_bounded_sends(
    state: &AppState,
    pushes: Vec<(Uuid, SecurityPush)>,
    batch: Option<FollowUpBatch>,
) {
    let mut by_recipient: Vec<(Uuid, Vec<SecurityPush>)> = Vec::new();
    for (recipient, push) in pushes {
        match by_recipient.iter_mut().find(|(r, _)| *r == recipient) {
            Some((_, list)) => list.push(push),
            None => by_recipient.push((recipient, vec![push])),
        }
    }
    let state = state.clone();
    crate::shutdown::spawn_follow_up(async move {
        use futures::StreamExt as _;
        futures::stream::iter(by_recipient)
            .for_each_concurrent(FOLLOW_UP_PARALLEL, |(recipient, list)| {
                let state = &state;
                async move {
                    let send = async {
                        for push in &list {
                            send_security_push(state, recipient, push).await;
                        }
                    };
                    if tokio::time::timeout(FOLLOW_UP_RECIPIENT_LIMIT, send)
                        .await
                        .is_err()
                    {
                        let notice_ids: Vec<Uuid> = list.iter().map(|p| p.notice_id).collect();
                        tracing::warn!(
                            recipient = %recipient,
                            notice_ids = ?notice_ids,
                            "notice: security pushes cut off after the time limit"
                        );
                    }
                }
            })
            .await;
        drop(batch);
    });
}

async fn message_event(
    state: &AppState,
    recipient: Uuid,
    channel_id: Uuid,
    message_id: Uuid,
) -> Option<ServerEvent> {
    let msg = crate::db::find_message_by_id(&state.db, message_id)
        .await
        .ok()??;
    let responses = crate::chat::messages::build_message_responses(&state.db, recipient, vec![msg])
        .await
        .ok()?;
    let message = serde_json::to_value(responses.into_iter().next()?).ok()?;
    Some(ServerEvent::MessageNew {
        channel_id,
        message,
    })
}

async fn notice_for_reader(
    state: &AppState,
    reader: Uuid,
    notice_id: Uuid,
) -> Option<SecurityNotice> {
    let mut conn = state.db.acquire().await.ok()?;
    let map = notices_by_message(&mut conn, reader, None, Some(&[notice_id]))
        .await
        .ok()?;
    map.into_values().next()
}

/// Run [`deliver`] in the background (after the recording transaction
/// committed). Errors are logged; the sweep retries.
pub fn spawn_delivery(state: &AppState, event_ids: Vec<Uuid>) {
    if event_ids.is_empty() {
        return;
    }
    let state = state.clone();
    crate::shutdown::spawn_follow_up(async move {
        if let Err(e) = deliver(&state, &event_ids).await {
            tracing::warn!(error = %e, "notice delivery failed; the sweep retries");
        }
    });
}

/// Deliver every undelivered event in the background (after a transition
/// that recorded events without returning their ids, e.g. a cascade).
pub fn spawn_pending_delivery(state: &AppState) {
    let state = state.clone();
    crate::shutdown::spawn_follow_up(async move {
        if let Err(e) = deliver_pending_from_request(&state).await {
            tracing::warn!(error = %e, "notice delivery failed; the sweep retries");
        }
    });
}

/// Events one sweep picks up at most.
pub const SWEEP_BATCH: i64 = 500;

/// The sweep step: deliver undelivered events, bounded. Returns how many
/// events were picked up.
pub async fn deliver_pending(state: &AppState) -> anyhow::Result<usize> {
    deliver_pending_bounded(state, SWEEP_BATCH).await
}

/// [`deliver_pending`] started by a request, in a task of its own.
///
/// Each push is sent right after its event, in this task, as [`deliver`]
/// does. Only the minute sweep hands its pushes to the background sender.
pub async fn deliver_pending_from_request(state: &AppState) -> anyhow::Result<usize> {
    deliver_pending_mode(state, SWEEP_BATCH, PushMode::Inline).await
}

/// [`deliver_pending`] with the batch bound given (tests).
///
/// Half the batch is the oldest undelivered events; the other half continues
/// from a cursor kept in `system_settings` and wraps around ([`rotate_window`]),
/// so events that keep failing (at either end) never take every sweep and each
/// leftover is reached within `ceil(undelivered / half)` sweeps
/// (`security_events` is append-only, so there is no per-event attempt count).
/// [`deliver`] still delivers oldest first.
pub async fn deliver_pending_bounded(state: &AppState, batch: i64) -> anyhow::Result<usize> {
    deliver_pending_mode(state, batch, PushMode::Detached).await
}

async fn deliver_pending_mode(
    state: &AppState,
    batch: i64,
    mode: PushMode,
) -> anyhow::Result<usize> {
    let half = (batch / 2).max(1);
    let rest = (batch - half).max(1);
    let mut ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM security_events WHERE delivered_at IS NULL
          ORDER BY created_at, id LIMIT $1",
    )
    .bind(half)
    .fetch_all(&state.db)
    .await?;
    // The rotating half runs under a transaction-scoped advisory lock, so
    // concurrent sweeps (several server processes) never move the cursor
    // backwards; a sweep that does not get the lock delivers only its oldest
    // half this time.
    let mut tx = state.db.begin().await?;
    let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtext($1))")
        .bind(SWEEP_CURSOR_KEY)
        .fetch_one(&mut *tx)
        .await?;
    let window = if locked {
        rotate_window(&mut tx, rest).await?
    } else {
        Vec::new()
    };
    tx.commit().await?;
    for (id, _) in window {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    let n = ids.len();
    deliver_then(state, &ids, mode).await?;
    Ok(n)
}

/// Follow-up pushes one sweep run claims at most.
pub const FOLLOW_UP_BATCH: i64 = 100;
/// Recipients whose follow-ups are sent at the same time.
pub const FOLLOW_UP_PARALLEL: usize = 8;
/// Time one recipient's follow-ups may take in a batch.
///
/// That recipient's pushes are sent one after another, each to all its
/// subscriptions at once; what is left at the limit is dropped and logged,
/// so a recipient whose addresses never answer holds only its own slot, and
/// at most this long.
pub const FOLLOW_UP_RECIPIENT_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// The sweep step: one follow-up push for each notice whose push was held
/// back and whose push interval has passed (`push_due_at`). Returns how many
/// pushes were sent.
///
/// The push carries the notice's count at this moment and the same collapse
/// key as the first one, so the phone replaces it. Each due notice is
/// claimed under its row lock (`FOR UPDATE SKIP LOCKED`) and its due time
/// cleared in the same transaction, so concurrent sweeps send it once, and
/// after downtime each notice gets one push however long ago it fell due.
/// The Kaiku DM message and the WebSocket hint were already updated when the
/// event joined; nothing else is sent.
///
/// No follow-up when the owner reported one of the notice's events ("That
/// wasn't me") after the notice's newest event joined: the owner acted on
/// the notice as it stands. The DM read position is not used, since any
/// session of the account can move it.
pub async fn push_due_follow_ups(state: &AppState) -> anyhow::Result<usize> {
    push_due_follow_ups_bounded(state, FOLLOW_UP_BATCH).await
}

/// [`push_due_follow_ups`] with the claim bound given (tests).
///
/// At most one batch is in flight per process: while the previous batch is
/// still being sent, nothing is claimed (the notices stay due for a later
/// run). The batch is sent in the background, [`FOLLOW_UP_PARALLEL`]
/// recipients at a time, each recipient's pushes one after another within
/// [`FOLLOW_UP_RECIPIENT_LIMIT`]. A push recorded as sent that then fails
/// (or is cut off by a server stop) is logged and not sent again.
pub async fn push_due_follow_ups_bounded(state: &AppState, limit: i64) -> anyhow::Result<usize> {
    #[derive(sqlx::FromRow)]
    struct Due {
        id: Uuid,
        recipient_id: Uuid,
        subject_id: Uuid,
        event_type: String,
        severity: String,
        count: i32,
        actor_kind: Option<String>,
        actor_user_id: Option<Uuid>,
        dealt_with: bool,
    }
    let Some(batch) = state.push.begin_follow_up_batch() else {
        tracing::debug!("sweep: previous follow-up batch still sending; nothing claimed");
        return Ok(0);
    };
    let mut tx = state.db.begin().await?;
    let due: Vec<Due> = sqlx::query_as(
        "WITH due AS (
             SELECT id, recipient_id, subject_id, event_type, severity, count
               FROM security_notices
              WHERE push_due_at IS NOT NULL AND push_due_at <= statement_timestamp()
              ORDER BY push_due_at
              LIMIT $1
              FOR UPDATE SKIP LOCKED
         )
         SELECT d.id, d.recipient_id, d.subject_id, d.event_type, d.severity, d.count,
                newest.actor_kind, newest.actor_user_id,
                EXISTS (
                    SELECT 1 FROM security_notice_events ne
                      JOIN security_events e ON e.id = ne.event_id
                     WHERE ne.notice_id = d.id
                       AND e.repudiated_at IS NOT NULL
                       AND e.repudiated_at >= (
                           SELECT MAX(e2.delivered_at) FROM security_notice_events ne2
                             JOIN security_events e2 ON e2.id = ne2.event_id
                            WHERE ne2.notice_id = d.id)
                ) AS dealt_with
           FROM due d
           LEFT JOIN LATERAL (
               SELECT e.actor_kind, e.actor_user_id
                 FROM security_notice_events ne
                 JOIN security_events e ON e.id = ne.event_id
                WHERE ne.notice_id = d.id
                ORDER BY e.created_at DESC, e.id DESC
                LIMIT 1
           ) newest ON TRUE",
    )
    .bind(limit)
    .fetch_all(&mut *tx)
    .await?;
    if due.is_empty() {
        tx.commit().await?;
        return Ok(0);
    }
    let mut pushes: Vec<(Uuid, SecurityPush)> = Vec::new();
    for d in due {
        let event_type = EventType::parse(&d.event_type);
        let send = !d.dealt_with && event_type.is_some();
        sqlx::query(
            "UPDATE security_notices
                SET push_due_at = NULL,
                    last_pushed_at = CASE WHEN $2 THEN clock_timestamp() ELSE last_pushed_at END
              WHERE id = $1",
        )
        .bind(d.id)
        .bind(send)
        .execute(&mut *tx)
        .await?;
        let Some(event_type) = event_type.filter(|_| send) else {
            continue;
        };
        let actor_id = match d.actor_kind.as_deref() {
            Some("admin" | "recovery_contact") => d.actor_user_id,
            _ => None,
        };
        pushes.push((
            d.recipient_id,
            SecurityPush {
                notice_id: d.id,
                event_type,
                severity: Severity::parse(&d.severity).unwrap_or(Severity::High),
                count: u32::try_from(d.count).unwrap_or(u32::MAX),
                subject_id: d.subject_id,
                actor_id,
            },
        ));
    }
    tx.commit().await?;
    // Sent in the background, like the immediate pushes: a push service or
    // endpoint that does not answer never holds up the sweep's other steps.
    let sent = pushes.len();
    if sent == 0 {
        return Ok(0);
    }
    spawn_bounded_sends(state, pushes, Some(batch));
    Ok(sent)
}

/// `system_settings` key of the notice sweep's rotating cursor.
pub const SWEEP_CURSOR_KEY: &str = "security.notice_sweep_cursor";

/// The next `rest` undelivered events after the sweep cursor, wrapping around
/// to the oldest; moves the cursor to the last one (or clears it when the
/// outbox is empty). Index range scans on `idx_security_events_undelivered`
/// (`(created_at, id) WHERE delivered_at IS NULL`). Caller holds the sweep's
/// advisory lock.
async fn rotate_window(
    conn: &mut PgConnection,
    rest: i64,
) -> sqlx::Result<Vec<(Uuid, DateTime<Utc>)>> {
    let cursor: Option<(DateTime<Utc>, Uuid)> = sqlx::query_as(
        "SELECT (value->>'created_at')::timestamptz, (value->>'id')::uuid
           FROM system_settings WHERE key = $1",
    )
    .bind(SWEEP_CURSOR_KEY)
    .fetch_optional(&mut *conn)
    .await?;
    let mut window: Vec<(Uuid, DateTime<Utc>)> = match cursor {
        Some((at, id)) => {
            let mut after: Vec<(Uuid, DateTime<Utc>)> = sqlx::query_as(
                "SELECT id, created_at FROM security_events
                  WHERE delivered_at IS NULL AND (created_at, id) > ($1, $2)
                  ORDER BY created_at, id LIMIT $3",
            )
            .bind(at)
            .bind(id)
            .bind(rest)
            .fetch_all(&mut *conn)
            .await?;
            let short = rest - i64::try_from(after.len()).unwrap_or(rest);
            if short > 0 {
                // The cursor reached the newest event: wrap around to the oldest.
                let wrapped: Vec<(Uuid, DateTime<Utc>)> = sqlx::query_as(
                    "SELECT id, created_at FROM security_events
                      WHERE delivered_at IS NULL AND (created_at, id) <= ($1, $2)
                      ORDER BY created_at, id LIMIT $3",
                )
                .bind(at)
                .bind(id)
                .bind(short)
                .fetch_all(&mut *conn)
                .await?;
                after.extend(wrapped);
            }
            after
        }
        None => {
            sqlx::query_as(
                "SELECT id, created_at FROM security_events WHERE delivered_at IS NULL
                  ORDER BY created_at, id LIMIT $1",
            )
            .bind(rest)
            .fetch_all(&mut *conn)
            .await?
        }
    };
    window.dedup();
    match window.last() {
        Some((id, at)) => {
            sqlx::query(
                "INSERT INTO system_settings (key, value)
                 VALUES ($1, jsonb_build_object('created_at', $2::timestamptz, 'id', $3::uuid))
                 ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value, updated_at = NOW()",
            )
            .bind(SWEEP_CURSOR_KEY)
            .bind(at)
            .bind(id)
            .execute(&mut *conn)
            .await?;
        }
        None => {
            sqlx::query("DELETE FROM system_settings WHERE key = $1")
                .bind(SWEEP_CURSOR_KEY)
                .execute(&mut *conn)
                .await?;
        }
    }
    Ok(window)
}

/// The notices of `reader`, keyed by message id.
///
/// Selected by message (`message_ids`) or by notice id (`notice_ids`). `ip`
/// and `place` are shown only on the reader's own notices (Part C: never in
/// a copy).
pub async fn notices_by_message(
    conn: &mut PgConnection,
    reader: Uuid,
    message_ids: Option<&[Uuid]>,
    notice_ids: Option<&[Uuid]>,
) -> sqlx::Result<HashMap<Uuid, SecurityNotice>> {
    #[derive(sqlx::FromRow)]
    struct Row {
        id: Uuid,
        message_id: Uuid,
        subject_id: Uuid,
        username: String,
        display_name: String,
        event_type: String,
        severity: String,
        count: i32,
        first_at: DateTime<Utc>,
        last_at: DateTime<Utc>,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT n.id, n.message_id, n.subject_id, u.username, u.display_name, n.event_type,
                n.severity, n.count, n.first_at, n.last_at
           FROM security_notices n
           JOIN users u ON u.id = n.subject_id
          WHERE n.recipient_id = $1
            AND ($2::uuid[] IS NULL OR n.message_id = ANY($2))
            AND ($3::uuid[] IS NULL OR n.id = ANY($3))",
    )
    .bind(reader)
    .bind(message_ids)
    .bind(notice_ids)
    .fetch_all(&mut *conn)
    .await?;
    if rows.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
    let mut events: HashMap<Uuid, Vec<EventRow>> = HashMap::new();
    // One past the cap, so `events_truncated` still sees more.
    let per_notice = i64::try_from(MAX_NOTICE_EVENTS + 1).unwrap_or(i64::MAX);
    for (notice_id, ev) in events_of_notices(conn, &ids, per_notice).await? {
        events.entry(notice_id).or_default().push(ev);
    }
    // Each authenticator's label is read once per call.
    let mut labels: HashMap<(Option<String>, Option<Uuid>), Option<String>> = HashMap::new();
    let mut out = HashMap::with_capacity(rows.len());
    for r in rows {
        let own = r.subject_id == reader;
        let evs = events.remove(&r.id).unwrap_or_default();
        let total = evs.len();
        let mut wire = Vec::with_capacity(total.min(MAX_NOTICE_EVENTS));
        for ev in evs.iter().take(MAX_NOTICE_EVENTS) {
            let key = (ev.authenticator_type.clone(), ev.authenticator_id);
            let label = if let Some(l) = labels.get(&key) {
                l.clone()
            } else {
                let l = authenticator_label(conn, ev).await?;
                labels.insert(key, l.clone());
                l
            };
            let mut w = ev.to_wire(own, label);
            // A copy of another member's event (the recovery contact, or an
            // administrator without elevation) shows nothing its reader could
            // not see before (`added_by::strip_for_copy`).
            if !own {
                crate::auth::added_by::strip_for_copy(
                    &mut w.details,
                    crate::auth::added_by::CopyReader::Copy,
                );
            }
            wire.push(w);
        }
        out.insert(
            r.message_id,
            SecurityNotice {
                notice_id: r.id,
                subject: NoticeSubject {
                    user_id: r.subject_id,
                    username: r.username,
                    display_name: r.display_name,
                },
                event_type: r.event_type,
                severity: r.severity,
                count: r.count,
                first_at: r.first_at,
                last_at: r.last_at,
                events: wire,
                events_truncated: total > MAX_NOTICE_EVENTS || i64::from(r.count) > total as i64,
            },
        );
    }
    Ok(out)
}

/// The current display label of an event's authenticator, if any.
pub async fn authenticator_label(
    conn: &mut PgConnection,
    ev: &EventRow,
) -> sqlx::Result<Option<String>> {
    match crate::auth::strong::AuthenticatorRef::from_columns(
        ev.authenticator_type.as_deref(),
        ev.authenticator_id,
    ) {
        Some(a) => crate::auth::strong::authenticator_label(conn, a).await,
        None => Ok(None),
    }
}

/// English fallback text of a notice message (C16: clients render their
/// own text from `security_notice`; older clients show this).
fn fallback_content(event_type: &str, count: i32) -> String {
    let what = event_type.replace('_', " ");
    if count > 1 {
        format!("Security notice: {what} ({count})")
    } else {
        format!("Security notice: {what}")
    }
}
