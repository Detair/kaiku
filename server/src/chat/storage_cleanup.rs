//! Deleting stored objects whose rows are gone.
//!
//! Removing a `file_attachments` row (directly, through a soft-deleted
//! message or through a foreign-key cascade) queues its object keys in
//! `storage_pending_deletes` inside the same transaction (database trigger,
//! migration `20261123000000`). This module deletes the queued objects.
//!
//! It runs as its own periodic task ([`spawn`]), separate from every other
//! sweep, so a slow or hanging object store delays nothing else:
//!
//! - **Claim.** Due keys (`next_attempt_at <= now()`) are claimed with `FOR UPDATE SKIP LOCKED` and
//!   leased for [`LEASE`], so overlapping drains (a second server instance, the post-delete
//!   [`spawn_drain`]) never take the same key. A crashed drain's lease simply runs out.
//! - **Two lanes.** Each tick's row budget is split in half: the *fresh* lane takes never-tried
//!   keys, newest first, so a file deleted just now does not wait behind an old backlog; the
//!   *retry* lane takes due retries (`attempts > 0`, `next_attempt_at <= now()`), the longest-due
//!   first, so a key that failed is retried once its backoff ran out however many new keys arrive.
//!   A lane may use what the other leaves unused. The claimed keys are sorted explicitly (claims
//!   return no order) and executed alternating, a retry first, so both lanes progress when the time
//!   budget ends mid-tick. A claimed key that was not attempted is released with its original due
//!   time and attempt count; only a failed attempt advances the backoff.
//! - **Retry guarantee.** Every tick attempts at least one due retry, always the longest-due one:
//!   the first call of a tick is a retry, and a delete is limited to [`DELETE_TIMEOUT`], half of
//!   [`TICK_BUDGET`], so at least two calls fit. Unattempted retries keep their place, and keys
//!   that become due later queue behind them. So the retry at position p of the due queue is
//!   attempted within p ticks (p × [`TICK_INTERVAL`]), however slow the store and however many new
//!   keys arrive.
//! - **Try now.** After a delete commits, [`spawn_drain`] tries exactly the keys that delete queued
//!   (fresh only, at most [`TRY_NOW_ROWS`]); the rest is the worker's.
//! - **Bounds.** At most [`TICK_ROWS`] keys and [`TICK_BUDGET`] wall time per tick; every object
//!   delete gives up after [`DELETE_TIMEOUT`]. Keys claimed but not reached in time are released
//!   without counting.
//! - **Backoff.** A failed key is retried after [`backoff`]: 1 min, doubling up to 6 h. It never
//!   blocks other keys and is never dropped; every [`ESCALATE_EVERY`] failed attempts it is logged
//!   at error level.
//! - **Done.** A key leaves the table only after its object delete succeeded or the object was
//!   already gone.
//! - **Backfill.** Attachments of messages deleted before the migration are removed in batches of
//!   [`BACKFILL_BATCH`] rows, one transaction each, skipping rows other transactions hold; the
//!   trigger queues their keys. When nothing is left the backfill records that it finished and
//!   stays idle.
//! - **Gauges.** Each tick records the queue length and the oldest key's age
//!   (`kaiku_storage_pending_deletes`, `kaiku_storage_oldest_pending_delete_seconds`).

use std::time::{Duration, Instant};

use sqlx::PgPool;

use super::S3Client;
use crate::api::AppState;
use crate::util::keep_running;

/// Interval between two worker ticks.
pub const TICK_INTERVAL: Duration = Duration::from_secs(30);
/// Wall-time budget of one tick's object deletes.
pub const TICK_BUDGET: Duration = Duration::from_secs(20);
/// Keys handled per tick at most.
pub const TICK_ROWS: i64 = 200;
/// Keys handled by the post-delete drain ([`spawn_drain`]).
pub const TRY_NOW_ROWS: i64 = 50;
/// Time limit of one object delete (SDK retries included).
pub const DELETE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a claimed key is reserved for the drain that claimed it.
pub const LEASE: Duration = Duration::from_mins(5);
/// First retry delay; doubles per failed attempt.
pub const BACKOFF_BASE: Duration = Duration::from_mins(1);
/// Longest retry delay.
pub const BACKOFF_MAX: Duration = Duration::from_hours(6);
/// A key that still cannot be deleted is logged at error level once: when
/// it has failed this many times…
pub const ESCALATE_ATTEMPTS: i32 = 8;
/// …or has been queued this long, whichever comes first.
pub const ESCALATE_AFTER: Duration = Duration::from_hours(6);
/// Attachment rows removed per backfill batch.
pub const BACKFILL_BATCH: i64 = 200;

/// Something that can delete stored objects (the S3 client; fakes in tests).
pub trait ObjectStore: Sync {
    /// Delete `key`, giving up after `limit`. A missing object is success.
    fn delete_object(
        &self,
        key: &str,
        limit: Duration,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send;
}

impl ObjectStore for S3Client {
    async fn delete_object(&self, key: &str, limit: Duration) -> Result<(), String> {
        self.delete_within(key, limit)
            .await
            .map_err(|e| e.to_string())
    }
}

/// Bounds of one drain.
#[derive(Debug, Clone, Copy)]
pub struct DrainLimits {
    /// Keys claimed at most.
    pub max_rows: i64,
    /// Wall time for the deletes.
    pub budget: Duration,
    /// Time limit of one delete.
    pub per_delete: Duration,
}

impl DrainLimits {
    /// The periodic worker's bounds.
    pub const TICK: Self = Self {
        max_rows: TICK_ROWS,
        budget: TICK_BUDGET,
        per_delete: DELETE_TIMEOUT,
    };
    /// The post-delete drain's bounds.
    pub const TRY_NOW: Self = Self {
        max_rows: TRY_NOW_ROWS,
        budget: TICK_BUDGET,
        per_delete: DELETE_TIMEOUT,
    };
}

/// What one drain did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DrainReport {
    /// Objects deleted (or already gone); their keys left the queue.
    pub deleted: usize,
    /// Deletes that failed; their keys were rescheduled.
    pub failed: usize,
    /// Claimed keys not reached within the budget; released unchanged.
    pub released: usize,
}

/// Retry delay after `attempts` failed attempts (1 min, 2 min, 4 min, …,
/// at most 6 h).
#[must_use]
pub fn backoff(attempts: i32) -> Duration {
    let exp = u32::try_from(attempts.saturating_sub(1))
        .unwrap_or(0)
        .min(16);
    BACKOFF_BASE
        .saturating_mul(2u32.saturating_pow(exp))
        .min(BACKOFF_MAX)
}

/// Whether a key with `attempts` failed attempts, queued for `age`, is
/// overdue.
const fn overdue(attempts: i32, age: Duration) -> bool {
    attempts >= ESCALATE_ATTEMPTS || age.as_secs() >= ESCALATE_AFTER.as_secs()
}

/// Whether failed attempt number `attempts` is the one to log at error level.
///
/// It is the first at which the key is overdue ([`ESCALATE_ATTEMPTS`]
/// failures or [`ESCALATE_AFTER`] in the queue, whichever comes first).
/// `age` is how long the key has been queued now, `age_before` how long it
/// had been at its previous failed attempt (`None`: this is the first).
#[must_use]
pub const fn escalates(attempts: i32, age: Duration, age_before: Option<Duration>) -> bool {
    let before = match age_before {
        Some(age_before) => overdue(attempts - 1, age_before),
        None => false,
    };
    overdue(attempts, age) && !before
}

const fn interval_secs(d: Duration) -> f64 {
    d.as_secs_f64()
}

/// Which keys a claim may take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    /// Never-tried keys, newest first.
    Fresh,
    /// Due retries (`attempts > 0`), longest-due first.
    Retry,
}

/// A claimed key with the state it had before the claim's lease.
#[derive(Debug, Clone, sqlx::FromRow)]
struct Claimed {
    s3_key: String,
    attempts: i32,
    /// `next_attempt_at` before the lease; restored on release.
    due_at: chrono::DateTime<chrono::Utc>,
    created_at: chrono::DateTime<chrono::Utc>,
    /// When it last failed (`None`: never tried).
    last_attempt_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Claim up to `limit` due keys of one lane (optionally only `only`), and
/// lease them. One atomic statement; committed before any store call.
/// `RETURNING` has no order: callers sort with [`sort_lane`].
async fn claim(
    pool: &PgPool,
    lane: Lane,
    limit: i64,
    only: Option<&[String]>,
) -> sqlx::Result<Vec<Claimed>> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    // Two literal statements (one per lane); only the filter and order differ.
    let sql = match lane {
        Lane::Fresh => {
            "UPDATE storage_pending_deletes d
             SET next_attempt_at = NOW() + make_interval(secs => $2)
             FROM (
                 SELECT s3_key, next_attempt_at AS due_at FROM storage_pending_deletes
                 WHERE next_attempt_at <= NOW() AND attempts = 0
                   AND ($3::text[] IS NULL OR s3_key = ANY($3))
                 ORDER BY created_at DESC, s3_key
                 LIMIT $1
                 FOR UPDATE SKIP LOCKED
             ) due
             WHERE d.s3_key = due.s3_key
             RETURNING d.s3_key, d.attempts, due.due_at, d.created_at, d.last_attempt_at"
        }
        Lane::Retry => {
            "UPDATE storage_pending_deletes d
             SET next_attempt_at = NOW() + make_interval(secs => $2)
             FROM (
                 SELECT s3_key, next_attempt_at AS due_at FROM storage_pending_deletes
                 WHERE next_attempt_at <= NOW() AND attempts > 0
                   AND ($3::text[] IS NULL OR s3_key = ANY($3))
                 ORDER BY next_attempt_at, s3_key
                 LIMIT $1
                 FOR UPDATE SKIP LOCKED
             ) due
             WHERE d.s3_key = due.s3_key
             RETURNING d.s3_key, d.attempts, due.due_at, d.created_at, d.last_attempt_at"
        }
    };
    sqlx::query_as(sql)
        .bind(limit)
        .bind(interval_secs(LEASE))
        .bind(only)
        .fetch_all(pool)
        .await
}

/// Put a lane's claimed keys in execution order: retries longest-due
/// first, fresh keys newest first (key as tie-breaker).
fn sort_lane(lane: Lane, keys: &mut [Claimed]) {
    match lane {
        Lane::Retry => keys.sort_by(|a, b| (a.due_at, &a.s3_key).cmp(&(b.due_at, &b.s3_key))),
        Lane::Fresh => {
            keys.sort_by(|a, b| (b.created_at, &a.s3_key).cmp(&(a.created_at, &b.s3_key)));
        }
    }
}

/// Claim one tick's keys (half the budget per lane, each lane may use what
/// the other leaves) and return them in execution order: the lanes
/// alternate, a retry first.
async fn claim_tick(pool: &PgPool, max_rows: i64) -> sqlx::Result<Vec<Claimed>> {
    let half = max_rows / 2;
    let mut retries = claim(pool, Lane::Retry, half, None).await?;
    let mut fresh = claim(pool, Lane::Fresh, max_rows - len_i64(&retries), None).await?;
    let left = max_rows - len_i64(&retries) - len_i64(&fresh);
    retries.extend(claim(pool, Lane::Retry, left, None).await?);
    sort_lane(Lane::Retry, &mut retries);
    sort_lane(Lane::Fresh, &mut fresh);
    Ok(interleave(retries, fresh))
}

fn len_i64<T>(v: &[T]) -> i64 {
    i64::try_from(v.len()).unwrap_or(i64::MAX)
}

/// Two lanes alternating: a, b, a, b, … (the rest of the longer one last).
fn interleave<T>(a: Vec<T>, b: Vec<T>) -> Vec<T> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    let (mut a, mut b) = (a.into_iter(), b.into_iter());
    loop {
        match (a.next(), b.next()) {
            (None, None) => return out,
            (x, y) => out.extend(x.into_iter().chain(y)),
        }
    }
}

/// Delete up to `limits.max_rows` due objects within `limits.budget`
/// (both lanes, see the module docs).
///
/// Without object storage nothing happens (the keys stay queued).
pub async fn drain_pending_deletes<S: ObjectStore>(
    pool: &PgPool,
    store: Option<&S>,
    limits: DrainLimits,
) -> sqlx::Result<DrainReport> {
    let Some(store) = store else {
        return Ok(DrainReport::default());
    };
    let claimed = claim_tick(pool, limits.max_rows).await?;
    delete_claimed(pool, store, limits, claimed, None).await
}

/// Delete the claimed keys in order; stop early at the wall-time budget or
/// when `stop` fires (after the store call in progress), releasing the rest.
async fn delete_claimed<S: ObjectStore>(
    pool: &PgPool,
    store: &S,
    limits: DrainLimits,
    claimed: Vec<Claimed>,
    stop: Option<&tokio::sync::watch::Receiver<bool>>,
) -> sqlx::Result<DrainReport> {
    let mut report = DrainReport::default();
    let started = Instant::now();
    let mut rest = claimed.into_iter();
    for claimed in rest.by_ref() {
        let left = limits.budget.saturating_sub(started.elapsed());
        if left.is_zero() || stop.is_some_and(|s| *s.borrow()) {
            release(pool, &claimed).await?;
            report.released += 1;
            break;
        }
        let (key, attempts) = (&claimed.s3_key, claimed.attempts);
        match store.delete_object(key, limits.per_delete.min(left)).await {
            Ok(()) => {
                sqlx::query("DELETE FROM storage_pending_deletes WHERE s3_key = $1")
                    .bind(key)
                    .execute(pool)
                    .await?;
                report.deleted += 1;
            }
            Err(e) => {
                let attempts = attempts.saturating_add(1);
                tracing::warn!(
                    s3_key = %key,
                    attempts,
                    error = %e,
                    "Failed to delete stored object; will retry"
                );
                let age = |at: chrono::DateTime<chrono::Utc>| {
                    (at - claimed.created_at).to_std().unwrap_or_default()
                };
                let queued_for = age(chrono::Utc::now());
                if escalates(attempts, queued_for, claimed.last_attempt_at.map(age)) {
                    tracing::error!(
                        s3_key = %key,
                        attempts,
                        queued_hours = queued_for.as_secs() / 3600,
                        "Stored object still cannot be deleted; it stays queued and is retried \
                         (see the admin guide, \"Files that cannot be deleted\")"
                    );
                }
                sqlx::query(
                    "UPDATE storage_pending_deletes
                     SET attempts = $2,
                         last_attempt_at = NOW(),
                         next_attempt_at = NOW() + make_interval(secs => $3)
                     WHERE s3_key = $1",
                )
                .bind(key)
                .bind(attempts)
                .bind(interval_secs(backoff(attempts)))
                .execute(pool)
                .await?;
                report.failed += 1;
            }
        }
    }
    for claimed in rest {
        release(pool, &claimed).await?;
        report.released += 1;
    }
    Ok(report)
}

/// Give a claimed key back unattempted: its original due time (its place
/// in the queue) and attempt count are restored; only a failed attempt
/// advances the backoff.
async fn release(pool: &PgPool, claimed: &Claimed) -> sqlx::Result<()> {
    sqlx::query("UPDATE storage_pending_deletes SET next_attempt_at = $2 WHERE s3_key = $1")
        .bind(&claimed.s3_key)
        .bind(claimed.due_at)
        .execute(pool)
        .await?;
    Ok(())
}

/// One backfill batch: remove up to `batch` attachment rows of
/// soft-deleted messages (the trigger queues their objects).
///
/// Returns `None` once the backfill has finished (recorded, then idle),
/// otherwise the number of rows removed. Rows locked by other transactions
/// are skipped and picked up by a later batch.
pub async fn backfill_batch(pool: &PgPool, batch: i64) -> sqlx::Result<Option<u64>> {
    let finished: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT finished_at FROM storage_cleanup_backfill")
            .fetch_optional(pool)
            .await?
            .flatten();
    if finished.is_some() {
        return Ok(None);
    }
    let mut tx = pool.begin().await?;
    let removed = sqlx::query(
        "DELETE FROM file_attachments
         WHERE id IN (
             SELECT fa.id
             FROM file_attachments fa
             JOIN messages m ON m.id = fa.message_id
             WHERE m.deleted_at IS NOT NULL
             LIMIT $1
             FOR UPDATE OF fa SKIP LOCKED
         )",
    )
    .bind(batch)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if removed == 0 {
        // Finished only when nothing is left at all, not merely skipped.
        let left: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM file_attachments fa
                 JOIN messages m ON m.id = fa.message_id
                 WHERE m.deleted_at IS NOT NULL
             )",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !left {
            sqlx::query("UPDATE storage_cleanup_backfill SET finished_at = NOW()")
                .execute(&mut *tx)
                .await?;
            tx.commit().await?;
            tracing::info!("Clean-up of files of earlier deleted messages finished");
            return Ok(None);
        }
    }
    tx.commit().await?;
    Ok(Some(removed))
}

/// Record the queue length and the oldest key's age.
async fn record_queue_state(pool: &PgPool) -> sqlx::Result<()> {
    let (pending, oldest): (i64, Option<f64>) = sqlx::query_as(
        "SELECT COUNT(*), EXTRACT(EPOCH FROM NOW() - MIN(created_at))::float8
         FROM storage_pending_deletes",
    )
    .fetch_one(pool)
    .await?;
    let pending = u64::try_from(pending).unwrap_or(0);
    // Whole seconds are enough for an age gauge.
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let oldest = oldest.unwrap_or(0.0).max(0.0) as u64;
    crate::observability::metrics::set_storage_pending_deletes(pending, oldest);
    tracing::debug!(
        pending,
        oldest_age_seconds = oldest,
        "Pending object deletes"
    );
    Ok(())
}

/// One worker tick: a backfill batch, a bounded drain, the gauges.
pub async fn run_tick<S: ObjectStore>(pool: &PgPool, store: Option<&S>) {
    let (_keep, never) = tokio::sync::watch::channel(false);
    run_tick_until(pool, store, DrainLimits::TICK, &never).await;
}

async fn run_tick_until<S: ObjectStore>(
    pool: &PgPool,
    store: Option<&S>,
    limits: DrainLimits,
    stop: &tokio::sync::watch::Receiver<bool>,
) {
    if let Err(e) = backfill_batch(pool, BACKFILL_BATCH).await {
        tracing::warn!(error = %e, "Clean-up of files of earlier deleted messages failed");
    }
    let drained = match store {
        Some(store) => match claim_tick(pool, limits.max_rows).await {
            Ok(claimed) => delete_claimed(pool, store, limits, claimed, Some(stop)).await,
            Err(e) => Err(e),
        },
        None => Ok(DrainReport::default()),
    };
    match drained {
        Ok(r) if r.deleted + r.failed + r.released > 0 => tracing::debug!(
            deleted = r.deleted,
            failed = r.failed,
            released = r.released,
            "Object clean-up tick"
        ),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "Draining pending object deletes failed"),
    }
    if let Err(e) = record_queue_state(pool).await {
        tracing::warn!(error = %e, "Reading the object clean-up queue failed");
    }
}

/// Queue every file of `user_id` for deletion: the attachments of the
/// messages they wrote, their data exports and their profile picture.
///
/// For account deletion (self-service and admin): the messages stay
/// anonymized, the files go. Call in the transaction that deletes the user
/// row, after locking the account.
///
/// Returns the queued object keys (for [`spawn_drain`] after the commit).
pub async fn remove_files_of_user(
    conn: &mut sqlx::PgConnection,
    user_id: uuid::Uuid,
) -> sqlx::Result<Vec<String>> {
    // Messages being written by the account finish now, later ones wait and
    // find no author.
    sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR UPDATE")
        .bind(user_id)
        .execute(&mut *conn)
        .await?;
    // The messages first, like every other delete (message, channel, server):
    // the reverse order could deadlock with them. An upload in progress holds
    // its message's lock too: it commits before this, or finds no author.
    sqlx::query(
        "WITH mine AS (
             SELECT id FROM messages WHERE user_id = $1 ORDER BY id FOR NO KEY UPDATE
         )
         SELECT count(*) FROM mine",
    )
    .bind(user_id)
    .execute(&mut *conn)
    .await?;
    // The trigger queues the objects of the removed rows.
    let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "DELETE FROM file_attachments fa USING messages m
         WHERE m.id = fa.message_id AND m.user_id = $1
         RETURNING fa.s3_key, fa.thumbnail_s3_key, fa.medium_s3_key",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;
    // Removing the export jobs makes an export that is still being built find
    // no job when it is done, and queue its archive itself. `avatar_url` holds
    // an address of ours or of a sign-in provider: only the person's own
    // folder counts.
    let own: Vec<String> = sqlx::query_scalar(
        "WITH jobs AS (
             DELETE FROM data_export_jobs WHERE user_id = $1 RETURNING s3_key
         ), files AS (
             SELECT s3_key AS k FROM jobs
             UNION
             SELECT split_part(substring(avatar_url FROM 'avatars/.*$'), '?', 1)
               FROM users WHERE id = $1
         )
         INSERT INTO storage_pending_deletes (s3_key)
         SELECT k FROM files
          WHERE starts_with(k, 'exports/' || $1::text || '/')
             OR starts_with(k, 'avatars/' || $1::text || '/')
         ON CONFLICT (s3_key) DO NOTHING
         RETURNING s3_key",
    )
    .bind(user_id)
    .fetch_all(conn)
    .await?;
    Ok(rows
        .into_iter()
        .flat_map(|(a, b, c)| [Some(a), b, c])
        .flatten()
        .filter(|k| !k.is_empty())
        .chain(own)
        .collect())
}

/// Queue one object that no row refers to (any more).
pub async fn queue_object(pool: &PgPool, s3_key: &str) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO storage_pending_deletes (s3_key) VALUES ($1) ON CONFLICT (s3_key) DO NOTHING",
    )
    .bind(s3_key)
    .execute(pool)
    .await?;
    Ok(())
}

/// The running object-cleanup worker.
///
/// [`CleanupWorker::shutdown`] stops it and waits; dropping the handle
/// stops it after the current tick without waiting.
#[must_use = "keep the handle to shut the worker down"]
pub struct CleanupWorker {
    stop: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl CleanupWorker {
    /// Stop the worker and wait for it: a tick in progress ends after the
    /// object-store call it is in (at most [`DELETE_TIMEOUT`]) and releases
    /// the keys it has not reached. A killed tick loses nothing either: its
    /// keys come back when their [`LEASE`] runs out.
    pub async fn shutdown(self) {
        let _ = self.stop.send(true);
        if let Err(e) = self.task.await {
            if e.is_panic() {
                tracing::error!(error = %e, "Object clean-up worker panicked");
            }
        }
    }
}

/// Start the object-cleanup worker (its own task, every [`TICK_INTERVAL`]).
pub fn spawn(state: &AppState) -> CleanupWorker {
    spawn_with(
        state.db.clone(),
        state.s3.clone(),
        TICK_INTERVAL,
        DrainLimits::TICK,
    )
}

/// [`spawn`] with an explicit store, interval and bounds (tests).
pub fn spawn_with<S: ObjectStore + Send + 'static>(
    pool: PgPool,
    store: Option<S>,
    every: Duration,
    limits: DrainLimits,
) -> CleanupWorker {
    let (stop, mut stopped) = tokio::sync::watch::channel(false);
    let task = tokio::spawn(keep_running("storage_cleanup", async move || {
        let mut interval = tokio::time::interval(every);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                _ = stopped.changed() => return,
            }
            if *stopped.borrow() {
                return;
            }
            run_tick_until(&pool, store.as_ref(), limits, &stopped).await;
        }
    }));
    CleanupWorker { stop, task }
}

/// How long an upload may take from announcing its keys to its commit.
///
/// The commit is that of the attachment row that owns the objects. Far above
/// the longest upload request; after it the worker removes what is still
/// announced.
pub const UPLOAD_GRACE: Duration = Duration::from_mins(30);

/// The object keys of one upload, owned by the outbox until the attachment
/// row that will own them is committed.
///
/// [`UploadKeys::announce`] queues the keys for deletion, due
/// [`UPLOAD_GRACE`] from now, **before** anything is written to the object
/// store. The transaction that inserts the attachment row takes them out of
/// the queue again ([`UploadKeys::keep_in`]), so its commit hands them over
/// atomically. Whatever else happens to the request — an error, its future
/// dropped at any point (the client went away, the server is shutting down),
/// the process killed — the keys are still queued and the worker deletes the
/// objects. Dropping the guard makes whatever was not kept due at once and
/// tries it right away.
#[must_use = "an upload that does not keep its keys has them deleted"]
pub struct UploadKeys<S: ObjectStore + Clone + Send + 'static> {
    pool: PgPool,
    store: S,
    keys: Vec<String>,
    announced: std::time::Instant,
    /// The keys the committed row references (set by `keep_in`).
    referenced: Vec<String>,
}

impl<S: ObjectStore + Clone + Send + 'static> UploadKeys<S> {
    /// Queue `keys` (every object this upload may write) for deletion after
    /// [`UPLOAD_GRACE`]. Call before the first write to the object store.
    pub async fn announce(pool: &PgPool, store: &S, keys: Vec<String>) -> sqlx::Result<Self> {
        sqlx::query(
            "INSERT INTO storage_pending_deletes (s3_key, next_attempt_at)
             SELECT k, NOW() + make_interval(secs => $2) FROM unnest($1::text[]) AS k
             ON CONFLICT (s3_key) DO NOTHING",
        )
        .bind(&keys)
        .bind(interval_secs(UPLOAD_GRACE))
        .execute(pool)
        .await?;
        Ok(Self {
            pool: pool.clone(),
            store: store.clone(),
            keys,
            announced: std::time::Instant::now(),
            referenced: Vec::new(),
        })
    }

    /// Inside the transaction that stores the attachment row: take the keys
    /// the row references (`referenced`) out of the queue, so that from its
    /// commit on the row owns them. Announced keys the row does not
    /// reference (a variant that was not made, or whose upload failed) stay
    /// queued and are deleted. Fails (and so fails the transaction) if the
    /// clean-up already took a referenced key: the upload outlived its grace
    /// period and its objects are going away.
    pub async fn keep_in(
        &mut self,
        tx: &mut sqlx::PgConnection,
        referenced: Vec<String>,
    ) -> sqlx::Result<()> {
        // Until the grace period is over, nothing has claimed the keys.
        if self.announced.elapsed() + LEASE >= UPLOAD_GRACE {
            return Err(sqlx::Error::RowNotFound);
        }
        let removed = sqlx::query(
            "DELETE FROM storage_pending_deletes
             WHERE s3_key = ANY($1) AND attempts = 0 AND next_attempt_at > NOW()",
        )
        .bind(&referenced)
        .execute(tx)
        .await?
        .rows_affected();
        if usize::try_from(removed).ok() == Some(referenced.len()) {
            self.referenced = referenced;
            Ok(())
        } else {
            Err(sqlx::Error::RowNotFound)
        }
    }

    /// The transaction with [`Self::keep_in`] committed: what the row
    /// references is its own now; the rest of the announced keys is removed
    /// right away.
    pub fn kept(mut self) {
        let referenced = std::mem::take(&mut self.referenced);
        self.keys.retain(|key| !referenced.contains(key));
    }
}

impl<S: ObjectStore + Clone + Send + 'static> Drop for UploadKeys<S> {
    fn drop(&mut self) {
        // What is still announced here was not kept: every key of an upload
        // that did not commit, or the unreferenced keys of one that did. (A
        // request cancelled right after its commit finds its referenced rows
        // gone and touches nothing of them.) They are due now. Without a
        // runtime to do it on, they stay queued for their grace period.
        if self.keys.is_empty() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let (pool, store) = (self.pool.clone(), self.store.clone());
        let keys = std::mem::take(&mut self.keys);
        runtime.spawn(async move {
            let due = sqlx::query(
                "UPDATE storage_pending_deletes SET next_attempt_at = NOW()
                 WHERE s3_key = ANY($1) AND attempts = 0",
            )
            .bind(&keys)
            .execute(&pool)
            .await;
            match due {
                Ok(_) => {
                    if let Err(e) = drain_keys(&pool, &store, &keys).await {
                        tracing::warn!(error = %e, "Removing the objects of an unfinished upload failed; queued");
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "Objects of an unfinished upload stay queued for their grace period");
                }
            }
        });
    }
}

/// Try the keys a just-committed delete queued (and only those), in the
/// background. Older keys are the worker's.
pub fn spawn_drain(state: &AppState, keys: Vec<String>) {
    if state.s3.is_none() || keys.is_empty() {
        return;
    }
    let pool = state.db.clone();
    let s3 = state.s3.clone();
    tokio::spawn(async move {
        let Some(s3) = s3 else { return };
        if let Err(e) = drain_keys(&pool, &s3, &keys).await {
            tracing::warn!(error = %e, "Draining pending object deletes failed");
        }
    });
}

/// The post-delete drain: claim and delete up to [`TRY_NOW_ROWS`] of
/// `keys` (fresh, due ones only); the rest stay queued for the worker.
pub async fn drain_keys<S: ObjectStore>(
    pool: &PgPool,
    store: &S,
    keys: &[String],
) -> sqlx::Result<DrainReport> {
    let mut claimed: Vec<Claimed> = Vec::new();
    for chunk in keys.chunks(usize::try_from(TRY_NOW_ROWS).unwrap_or(50)) {
        let room = TRY_NOW_ROWS - len_i64(&claimed);
        if room <= 0 {
            break;
        }
        claimed.extend(claim(pool, Lane::Fresh, room, Some(chunk)).await?);
    }
    sort_lane(Lane::Fresh, &mut claimed);
    delete_claimed(pool, store, DrainLimits::TRY_NOW, claimed, None).await
}

/// Object keys (original and variants) of a message's attachments; read
/// before deleting it, to hand to [`spawn_drain`] afterwards.
pub async fn attachment_keys_of_message(
    pool: &PgPool,
    message_id: uuid::Uuid,
) -> sqlx::Result<Vec<String>> {
    sqlx::query_scalar(
        "SELECT k FROM file_attachments fa,
             unnest(ARRAY[fa.s3_key, fa.thumbnail_s3_key, fa.medium_s3_key]) AS k
         WHERE fa.message_id = $1 AND k IS NOT NULL AND k <> ''",
    )
    .bind(message_id)
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_from_one_minute_up_to_six_hours() {
        let mins: Vec<u64> = (1..=10).map(|a| backoff(a).as_secs() / 60).collect();
        assert_eq!(mins, [1, 2, 4, 8, 16, 32, 64, 128, 256, 360]);
        assert_eq!(backoff(0), BACKOFF_BASE);
        assert_eq!(backoff(i32::MAX), BACKOFF_MAX);
    }

    /// The retry guarantee needs at least two store calls per tick.
    #[test]
    fn two_deletes_fit_into_a_tick() {
        assert!(DELETE_TIMEOUT * 2 <= TICK_BUDGET);
        assert!(TICK_ROWS >= 2);
    }

    /// One error-level line per stuck key: at its 8th failed attempt, or at
    /// the first failed attempt after 6 h in the queue, whichever comes
    /// first — and never again.
    #[test]
    fn a_stuck_key_escalates_once() {
        let hours = Duration::from_hours;
        // Attempts alone (a store that fails fast): the 8th.
        let by_attempts: Vec<i32> = (1..=60)
            .filter(|n| {
                let before = (*n > 1).then_some(Duration::ZERO);
                escalates(*n, Duration::ZERO, before)
            })
            .collect();
        assert_eq!(by_attempts, [ESCALATE_ATTEMPTS]);
        // Age alone (few, slow attempts): the first failure past 6 h.
        assert!(!escalates(2, hours(5), Some(hours(1))));
        assert!(escalates(3, hours(7), Some(hours(5))));
        assert!(!escalates(4, hours(13), Some(hours(7))), "escalated twice");
        // A first failure of a key that is already old.
        assert!(escalates(1, hours(6), None));
        // With the real backoff the 8th attempt comes before the 6 h.
        let until_eighth: Duration = (1..ESCALATE_ATTEMPTS).map(backoff).sum();
        assert!(until_eighth < ESCALATE_AFTER);
    }
}
