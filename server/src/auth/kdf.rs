//! Password hashing and checking (Argon2id): the only place that runs it.
//!
//! Every hash works in a block of memory (19 MiB with the default
//! parameters). All of it therefore goes through one process-wide gate:
//!
//! - at most `AUTH_KDF_CONCURRENCY` jobs run at a time (default [`DEFAULT_CONCURRENCY`]), each in
//!   one of as many reusable buffers, so the memory for password work is fixed;
//! - work of [`Lane::RequestStart`] takes at most half of the places, so sign-in keeps the rest;
//! - when every place is taken, a few callers wait for up to [`MAX_WAIT`]; any other gets
//!   [`KdfError::Busy`] (503 `SERVICE_UNAVAILABLE` with `Retry-After`, the same for every account).
//!
//! [`hash`], [`verify`] and [`verify_account`] take a place and run the job. A
//! caller that counts tries per account takes the place first ([`admit`]),
//! then counts the try and runs the job in its [`Place`]: a busy answer has
//! then counted nothing.
//!
//! The jobs run on the blocking thread pool, never on an async worker.
//! [`hash_password`] and [`verify_password`] skip the gate and block the
//! calling thread: they are for the host CLI, the dummy hash and tests only,
//! never for a request (`scripts/check_ci_guardrails.py` checks it).

use std::sync::{Arc, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{self, Output, ParamsString, PasswordHash, SaltString};
use argon2::{Algorithm, Argon2, Block, Params, Version};
use subtle::ConstantTimeEq;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Jobs at a time unless `AUTH_KDF_CONCURRENCY` says otherwise.
pub const DEFAULT_CONCURRENCY: usize = 4;
/// The largest accepted `AUTH_KDF_CONCURRENCY`.
pub const MAX_CONCURRENCY: usize = 64;
/// How long a caller waits for a free place.
pub const MAX_WAIT: Duration = Duration::from_secs(2);
/// `Retry-After` of the busy answer, in seconds.
pub const BUSY_RETRY_AFTER_SECS: u64 = 2;

/// Waiting callers per place.
const WAITING_PER_PLACE: usize = 4;
/// The most memory a stored hash may ask for, in KiB (64 MiB).
const MAX_STORED_M_COST: u32 = 64 * 1024;

/// A dummy hash used to equalize login timing.
///
/// When a login targets a non-existent user (or an account with no local
/// password), the handler still verifies the submitted password against this
/// hash so the request costs the same work as a real check. Without it,
/// missing users return before any hashing and are distinguishable by response
/// time (username enumeration). Computed once via [`hash_password`], so its
/// cost parameters match every real hash exactly.
pub static DUMMY_PASSWORD_HASH: LazyLock<String> = LazyLock::new(|| {
    // The plaintext is irrelevant: `verify_account` never accepts a match
    // with this hash; only its cost parameters matter.
    hash_password("kaiku-login-timing-equalizer").expect("dummy hash generation must not fail")
});

/// Who asks for a job.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lane {
    /// Sign-in, registration, setting a password, bot tokens: every place.
    Interactive,
    /// The start of an account request (recovery, "Secure my account"): at
    /// most half of the places.
    RequestStart,
}

/// Why a job gave no result.
#[derive(Debug, thiserror::Error)]
pub enum KdfError {
    /// Every place is taken and too many callers wait, or the wait was too
    /// long. Nothing was checked.
    #[error("too many password checks at once")]
    Busy,
    /// The input could not be hashed, or the stored hash not be parsed.
    #[error("password hashing failed: {0}")]
    Hash(password_hash::Error),
    /// The blocking task did not finish.
    #[error("password job failed: {0}")]
    Task(#[from] tokio::task::JoinError),
}

impl From<password_hash::Error> for KdfError {
    fn from(e: password_hash::Error) -> Self {
        Self::Hash(e)
    }
}

/// The working memory of one job, allocated on first use and kept.
#[derive(Default)]
struct Buffer(Vec<Block>);

impl Buffer {
    /// Run `f` on `count` blocks: the kept ones, or, for a stored hash that
    /// needs more than the default, a temporary allocation.
    fn with<T>(&mut self, count: usize, f: impl FnOnce(&mut [Block]) -> T) -> T {
        let kept = Params::DEFAULT.block_count();
        if count > kept {
            return f(&mut vec![Block::new(); count]);
        }
        if self.0.is_empty() {
            self.0 = vec![Block::new(); kept];
        }
        f(&mut self.0[..count])
    }
}

/// Jobs running now and the most that ever ran at once.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Jobs started since the process started.
    pub started: u64,
    /// Jobs running now, both lanes.
    pub running: usize,
    /// Jobs of [`Lane::RequestStart`] running now.
    pub running_request_start: usize,
    /// The most jobs that ran at once, both lanes.
    pub peak: usize,
    /// The most jobs of [`Lane::RequestStart`] that ran at once.
    pub peak_request_start: usize,
}

/// Callers waiting for a place.
#[derive(Default)]
struct Waiting {
    total: usize,
    request_start: usize,
}

/// A fixed number of places for password jobs.
struct Gate {
    places: usize,
    slots: Arc<Semaphore>,
    /// The part of `slots` [`Lane::RequestStart`] may hold.
    request_start_share: Arc<Semaphore>,
    max_wait: Duration,
    waiting: Mutex<Waiting>,
    buffers: Mutex<Vec<Buffer>>,
    stats: Mutex<Stats>,
}

/// A free place, held for one job.
///
/// Dropped unused, it is free again at once. Once the job runs, the place
/// belongs to the job and stays taken until the job is done, even when the
/// caller goes away.
#[must_use]
pub struct Place {
    gate: Arc<Gate>,
    lane: Lane,
    /// The part of the places [`Lane::RequestStart`] may hold.
    _share: Option<OwnedSemaphorePermit>,
    _slot: OwnedSemaphorePermit,
}

impl Place {
    /// [`hash`] in this place.
    pub async fn hash(self, secret: &str) -> Result<String, KdfError> {
        let secret = secret.to_owned();
        Ok(self.run(move |buffer| hash_in(buffer, &secret)).await??)
    }

    /// [`verify`] in this place.
    pub async fn verify(self, secret: &str, stored: &str) -> Result<bool, KdfError> {
        let (secret, stored) = (secret.to_owned(), stored.to_owned());
        Ok(self
            .run(move |buffer| verify_in(buffer, &secret, &stored))
            .await??)
    }

    /// [`verify_account`] in this place.
    pub async fn verify_account(
        self,
        password: &str,
        stored: Option<&str>,
    ) -> Result<bool, KdfError> {
        let password = password.to_owned();
        let stored = stored.map(str::to_owned);
        self.run(move |buffer| {
            let hash = stored.as_deref().unwrap_or(&DUMMY_PASSWORD_HASH);
            let ok = verify_in(buffer, &password, hash).unwrap_or(false);
            stored.is_some() && ok
        })
        .await
    }

    /// Run `job` on the blocking pool; the place goes with it.
    async fn run<T, F>(self, job: F) -> Result<T, KdfError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Buffer) -> T + Send + 'static,
    {
        Ok(tokio::task::spawn_blocking(move || {
            // Dropped in reverse order: the place is given back last.
            let place = self;
            let _running = place.gate.start(place.lane);
            let mut buffer = lock(&place.gate.buffers).pop().unwrap_or_default();
            let out = job(&mut buffer);
            lock(&place.gate.buffers).push(buffer);
            out
        })
        .await?)
    }
}

/// One waiting caller; leaves the queue on drop.
struct Queued<'a> {
    gate: &'a Gate,
    lane: Lane,
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        let mut waiting = lock(&self.gate.waiting);
        waiting.total -= 1;
        if self.lane == Lane::RequestStart {
            waiting.request_start -= 1;
        }
    }
}

/// One running job; no longer counted on drop.
struct Running<'a> {
    gate: &'a Gate,
    lane: Lane,
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let mut stats = lock(&self.gate.stats);
        stats.running -= 1;
        if self.lane == Lane::RequestStart {
            stats.running_request_start -= 1;
        }
    }
}

/// The values behind these locks stay consistent if a holder panics.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Gate {
    fn new(places: usize, max_wait: Duration) -> Self {
        let places = places.clamp(1, MAX_CONCURRENCY);
        Self {
            places,
            slots: Arc::new(Semaphore::new(places)),
            request_start_share: Arc::new(Semaphore::new((places / 2).max(1))),
            max_wait,
            waiting: Mutex::default(),
            buffers: Mutex::default(),
            stats: Mutex::default(),
        }
    }

    /// A free place at once, else a bounded wait for one.
    async fn admit(self: &Arc<Self>, lane: Lane) -> Result<Place, KdfError> {
        if let Some(place) = self.try_admit(lane) {
            return Ok(place);
        }
        let _queued = self.enqueue(lane).ok_or(KdfError::Busy)?;
        let place = async {
            let share = match lane {
                Lane::Interactive => None,
                Lane::RequestStart => {
                    Some(Arc::clone(&self.request_start_share).acquire_owned().await)
                }
            };
            let slot = Arc::clone(&self.slots).acquire_owned().await;
            (share, slot)
        };
        match tokio::time::timeout(self.max_wait, place).await {
            Ok((share, Ok(slot))) => Ok(Place {
                gate: Arc::clone(self),
                lane,
                _share: share.transpose().map_err(|_| KdfError::Busy)?,
                _slot: slot,
            }),
            // Too long; the semaphores are never closed.
            Ok((_, Err(_))) | Err(_) => Err(KdfError::Busy),
        }
    }

    fn try_admit(self: &Arc<Self>, lane: Lane) -> Option<Place> {
        let share = match lane {
            Lane::Interactive => None,
            Lane::RequestStart => Some(
                Arc::clone(&self.request_start_share)
                    .try_acquire_owned()
                    .ok()?,
            ),
        };
        let slot = Arc::clone(&self.slots).try_acquire_owned().ok()?;
        Some(Place {
            gate: Arc::clone(self),
            lane,
            _share: share,
            _slot: slot,
        })
    }

    /// Join the queue, or `None` when it is full. [`Lane::RequestStart`]
    /// fills at most half of it, so sign-in can still wait.
    fn enqueue(&self, lane: Lane) -> Option<Queued<'_>> {
        let limit = WAITING_PER_PLACE * self.places;
        let mut waiting = lock(&self.waiting);
        if waiting.total >= limit {
            return None;
        }
        if lane == Lane::RequestStart {
            if waiting.request_start >= limit / 2 {
                return None;
            }
            waiting.request_start += 1;
        }
        waiting.total += 1;
        drop(waiting);
        Some(Queued { gate: self, lane })
    }

    fn start(&self, lane: Lane) -> Running<'_> {
        let mut stats = lock(&self.stats);
        stats.started += 1;
        stats.running += 1;
        stats.peak = stats.peak.max(stats.running);
        if lane == Lane::RequestStart {
            stats.running_request_start += 1;
            stats.peak_request_start = stats.peak_request_start.max(stats.running_request_start);
        }
        drop(stats);
        Running { gate: self, lane }
    }
}

static GATE: OnceLock<Arc<Gate>> = OnceLock::new();

fn gate() -> &'static Arc<Gate> {
    GATE.get_or_init(|| Arc::new(Gate::new(DEFAULT_CONCURRENCY, MAX_WAIT)))
}

/// Set the number of jobs at a time (once, at start, before the first job)
/// and compute the dummy hash, so the first sign-in is not slower.
pub fn configure(concurrency: usize) {
    if GATE
        .set(Arc::new(Gate::new(concurrency, MAX_WAIT)))
        .is_err()
    {
        tracing::warn!("AUTH_KDF_CONCURRENCY was set after the first password job; ignored");
    }
    LazyLock::force(&DUMMY_PASSWORD_HASH);
}

/// What the integration tests see and hold of this process's gate.
#[doc(hidden)]
pub mod test_hooks {
    use super::{gate, lock, Arc, OwnedSemaphorePermit, Stats};

    /// Callers waiting for a place now.
    #[must_use]
    pub fn waiting() -> usize {
        lock(&gate().waiting).total
    }

    /// The job counters of this process.
    #[must_use]
    pub fn stats() -> Stats {
        *lock(&gate().stats)
    }

    /// Take every place until the returned value is dropped. The gate is
    /// process-wide: the tests run one per process (`cargo nextest`).
    pub async fn occupy_all() -> OwnedSemaphorePermit {
        let gate = gate();
        let all = u32::try_from(gate.places).expect("at most 64 places");
        Arc::clone(&gate.slots)
            .acquire_many_owned(all)
            .await
            .expect("the gate is never closed")
    }
}

/// Take a place for one job: at once when one is free, else after a bounded
/// wait, else [`KdfError::Busy`].
pub async fn admit(lane: Lane) -> Result<Place, KdfError> {
    gate().admit(lane).await
}

/// Hash `secret` with a fresh salt; the PHC string to store.
pub async fn hash(lane: Lane, secret: &str) -> Result<String, KdfError> {
    admit(lane).await?.hash(secret).await
}

/// Whether `secret` matches the stored PHC string. [`KdfError::Hash`] when
/// that is not a PHC string at all.
pub async fn verify(lane: Lane, secret: &str, stored: &str) -> Result<bool, KdfError> {
    admit(lane).await?.verify(secret, stored).await
}

/// Whether `password` is the account's.
///
/// Without a stored hash (an unknown user, no local password) the same work
/// runs against the dummy hash and the answer is `false`; its plaintext is
/// public, so a match with it never counts.
pub async fn verify_account(
    lane: Lane,
    password: &str,
    stored: Option<&str>,
) -> Result<bool, KdfError> {
    admit(lane).await?.verify_account(password, stored).await
}

/// Hash a password on this thread, outside the gate. Only for the host CLI,
/// the dummy hash and tests; a request uses [`hash`].
pub fn hash_password(password: &str) -> Result<String, password_hash::Error> {
    hash_in(&mut Buffer::default(), password)
}

/// Verify a password on this thread, outside the gate. Only for the host CLI
/// and tests; a request uses [`verify`] or [`verify_account`].
pub fn verify_password(password: &str, stored: &str) -> Result<bool, password_hash::Error> {
    verify_in(&mut Buffer::default(), password, stored)
}

/// Argon2id with the crate's default parameters and a random salt.
fn hash_in(buffer: &mut Buffer, secret: &str) -> Result<String, password_hash::Error> {
    let salt = SaltString::generate(&mut OsRng);
    let argon2 = Argon2::default();
    let hash = compute(buffer, &argon2, secret, &salt, Params::DEFAULT_OUTPUT_LEN)?;
    Ok(PasswordHash {
        algorithm: Algorithm::default().ident(),
        version: Some(Version::default().into()),
        params: ParamsString::try_from(argon2.params())?,
        salt: Some(salt.as_salt()),
        hash: Some(hash),
    }
    .to_string())
}

/// An error only when `stored` is not a PHC string; one that names another
/// algorithm, bad parameters or too much memory matches nothing.
fn verify_in(
    buffer: &mut Buffer,
    secret: &str,
    stored: &str,
) -> Result<bool, password_hash::Error> {
    let parsed = PasswordHash::new(stored)?;
    Ok(matches_parsed(buffer, secret, &parsed).unwrap_or(false))
}

/// Recompute with the hash's own algorithm, version, parameters and salt and
/// compare in constant time.
fn matches_parsed(
    buffer: &mut Buffer,
    secret: &str,
    parsed: &PasswordHash<'_>,
) -> Result<bool, password_hash::Error> {
    let (Some(salt), Some(expected)) = (parsed.salt, parsed.hash) else {
        return Ok(false);
    };
    let algorithm = Algorithm::try_from(parsed.algorithm)?;
    let version = parsed
        .version
        .map(Version::try_from)
        .transpose()?
        .unwrap_or_default();
    let params = Params::try_from(parsed)?;
    if params.m_cost() > MAX_STORED_M_COST {
        tracing::error!(
            m_cost = params.m_cost(),
            "a stored password hash asks for too much memory; refused"
        );
        return Ok(false);
    }
    let argon2 = Argon2::new(algorithm, version, params);
    let computed = compute(buffer, &argon2, secret, salt, expected.len())?;
    Ok(computed.as_bytes().ct_eq(expected.as_bytes()).into())
}

fn compute<'a>(
    buffer: &mut Buffer,
    argon2: &Argon2<'_>,
    secret: &str,
    salt: impl Into<password_hash::Salt<'a>>,
    output_len: usize,
) -> Result<Output, password_hash::Error> {
    let mut salt_bytes = [0u8; password_hash::Salt::MAX_LENGTH];
    let salt = salt.into().decode_b64(&mut salt_bytes)?;
    Output::init_with(output_len, |out| {
        buffer.with(argon2.params().block_count(), |blocks| {
            Ok(argon2.hash_password_into_with_memory(secret.as_bytes(), salt, out, blocks)?)
        })
    })
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use argon2::password_hash::{PasswordHasher, PasswordVerifier};

    use super::*;

    impl Gate {
        /// Take a place and run `job` in it.
        async fn run<T, F>(self: &Arc<Self>, lane: Lane, job: F) -> Result<T, KdfError>
        where
            T: Send + 'static,
            F: FnOnce(&mut Buffer) -> T + Send + 'static,
        {
            self.admit(lane).await?.run(job).await
        }
    }

    fn gate_of(places: usize, max_wait: Duration) -> Arc<Gate> {
        Arc::new(Gate::new(places, max_wait))
    }

    /// Occupy one place until the returned sender is dropped.
    async fn hold(gate: &Arc<Gate>, lane: Lane) -> mpsc::Sender<()> {
        let (release, wait) = mpsc::channel::<()>();
        let (started, on_start) = tokio::sync::oneshot::channel();
        let gate = Arc::clone(gate);
        tokio::spawn(async move {
            gate.run(lane, move |_| {
                let _ = started.send(());
                let _ = wait.recv();
            })
            .await
        });
        on_start.await.expect("the job starts");
        release
    }

    /// Wait until `n` callers are queued.
    async fn queued(gate: &Gate, n: usize) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while lock(&gate.waiting).total != n {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .expect("the callers queue");
    }

    #[test]
    fn roundtrip_verifies() {
        let hash = hash_password("correct horse battery staple").unwrap();
        assert!(verify_password("correct horse battery staple", &hash).unwrap());
        assert!(!verify_password("wrong password", &hash).unwrap());
    }

    #[test]
    fn dummy_hash_is_valid_and_never_matches_trivially() {
        // Must be a well-formed hash (so the login timing-equalizer path
        // returns Ok(false), not an error) and must not accept an empty guess.
        let dummy = DUMMY_PASSWORD_HASH.as_str();
        assert!(!verify_password("", dummy).unwrap());
        assert!(!verify_password("some-guess", dummy).unwrap());
    }

    #[tokio::test]
    async fn an_account_without_a_hash_never_matches() {
        let hash = hash_password("pw").unwrap();
        let lane = Lane::Interactive;
        assert!(verify_account(lane, "pw", Some(&hash)).await.unwrap());
        assert!(!verify_account(lane, "other", Some(&hash)).await.unwrap());
        assert!(!verify_account(lane, "kaiku-login-timing-equalizer", None)
            .await
            .unwrap());
        // Not a hash (a bot user's placeholder).
        assert!(!verify_account(lane, "x", Some("bot_token_only"))
            .await
            .unwrap());
    }

    #[test]
    fn hashes_of_the_plain_crate_api_verify_and_the_reverse() {
        let salt = SaltString::generate(&mut OsRng);
        let plain = Argon2::default()
            .hash_password(b"pass phrase", &salt)
            .unwrap()
            .to_string();
        assert!(verify_password("pass phrase", &plain).unwrap());
        assert!(!verify_password("pass phrasf", &plain).unwrap());

        let ours = hash_password("pass phrase").unwrap();
        let prefix = "$argon2id$v=19$m=19456,t=2,p=1$";
        assert!(plain.starts_with(prefix), "{plain}");
        assert!(ours.starts_with(prefix), "{ours}");
        let parsed = PasswordHash::new(&ours).unwrap();
        assert!(Argon2::default()
            .verify_password(b"pass phrase", &parsed)
            .is_ok());
        assert!(Argon2::default().verify_password(b"no", &parsed).is_err());
    }

    #[test]
    fn a_used_buffer_gives_the_same_results() {
        let mut buffer = Buffer::default();
        let first = hash_in(&mut buffer, "one").unwrap();
        let second = hash_in(&mut buffer, "two").unwrap();
        assert!(verify_in(&mut buffer, "one", &first).unwrap());
        assert!(verify_in(&mut buffer, "two", &second).unwrap());
        assert!(!verify_in(&mut buffer, "two", &first).unwrap());
        assert_eq!(buffer.0.len(), Params::DEFAULT.block_count());
    }

    #[test]
    fn hashes_with_other_parameters_verify_within_the_memory_limit() {
        let salt = SaltString::generate(&mut OsRng);
        let mut buffer = Buffer::default();
        for (algorithm, version, m, t, p, len) in [
            (Algorithm::Argon2id, Version::V0x13, 8 * 1024, 3, 1, 32),
            (Algorithm::Argon2id, Version::V0x13, 32 * 1024, 1, 2, 24),
            (Algorithm::Argon2id, Version::V0x13, 64 * 1024, 1, 1, 32),
            (Algorithm::Argon2i, Version::V0x10, 1024, 2, 1, 32),
        ] {
            let params = Params::new(m, t, p, Some(len)).unwrap();
            let stored = Argon2::new(algorithm, version, params)
                .hash_password(b"pw", &salt)
                .unwrap()
                .to_string();
            assert!(verify_in(&mut buffer, "pw", &stored).unwrap(), "{stored}");
            assert!(!verify_in(&mut buffer, "pW", &stored).unwrap(), "{stored}");
        }
        // The larger ones worked in a temporary buffer.
        assert_eq!(buffer.0.len(), Params::DEFAULT.block_count());

        let params = Params::new(MAX_STORED_M_COST + 1024, 1, 1, None).unwrap();
        let large = Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
            .hash_password(b"pw", &salt)
            .unwrap()
            .to_string();
        assert!(!verify_in(&mut buffer, "pw", &large).unwrap());
    }

    #[test]
    fn what_is_not_a_hash_is_an_error_and_a_foreign_one_matches_nothing() {
        assert!(verify_password("x", "bot_token_only").is_err());
        let scrypt = "$scrypt$ln=16,r=8,p=1$c2FsdHNhbHQ$aGFzaGhhc2hoYXNoaGFzaA";
        assert!(!verify_password("x", scrypt).unwrap());
        assert!(!verify_password("x", "$argon2id$v=19$m=19456,t=2,p=1").unwrap());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn never_more_jobs_at_once_than_places() {
        let gate = gate_of(3, Duration::from_secs(30));
        let mut callers = tokio::task::JoinSet::new();
        for i in 0..40 {
            let gate = Arc::clone(&gate);
            let lane = if i % 2 == 0 {
                Lane::Interactive
            } else {
                Lane::RequestStart
            };
            callers.spawn(async move {
                gate.run(lane, |_| std::thread::sleep(Duration::from_millis(5)))
                    .await
            });
        }
        let results = callers.join_all().await;
        let done = results.iter().filter(|r| r.is_ok()).count();
        assert!(results
            .iter()
            .all(|r| matches!(r, Ok(()) | Err(KdfError::Busy))));
        let stats = *lock(&gate.stats);
        assert!(done >= 3, "{done}");
        assert_eq!(stats.started, done as u64);
        assert!((1..=3).contains(&stats.peak), "{stats:?}");
        assert!(stats.peak_request_start <= 1, "{stats:?}");
        assert_eq!((stats.running, stats.running_request_start), (0, 0));
        assert!(lock(&gate.buffers).len() <= 3);
        assert_eq!(gate.slots.available_permits(), 3);
        assert_eq!(gate.request_start_share.available_permits(), 1);
    }

    #[tokio::test]
    async fn request_starts_leave_places_for_sign_in() {
        let gate = gate_of(4, Duration::from_secs(30));
        let first = hold(&gate, Lane::RequestStart).await;
        let second = hold(&gate, Lane::RequestStart).await;
        // The share is used up: a third start waits although places are free.
        let third = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.run(Lane::RequestStart, |_| ()).await }
        });
        queued(&gate, 1).await;
        // Sign-in takes the other places at once.
        let a = hold(&gate, Lane::Interactive).await;
        let b = hold(&gate, Lane::Interactive).await;
        assert_eq!(lock(&gate.stats).running, 4);
        // Sign-in waits now too; the starts still keep to their share.
        let waiting = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.run(Lane::Interactive, |_| ()).await }
        });
        queued(&gate, 2).await;
        drop(a);
        waiting.await.unwrap().expect("sign-in gets the free place");
        assert!(!third.is_finished());
        drop(first);
        third.await.unwrap().expect("the third start runs");
        drop((second, b));
        assert_eq!(lock(&gate.stats).peak_request_start, 2);
    }

    #[tokio::test]
    async fn a_full_queue_refuses_at_once() {
        let gate = gate_of(1, Duration::from_secs(30));
        let held = hold(&gate, Lane::Interactive).await;
        let mut waiting = tokio::task::JoinSet::new();
        let mut join = |lane| {
            let gate = Arc::clone(&gate);
            waiting.spawn(async move { gate.run(lane, |_| ()).await });
        };
        // Request starts fill at most half of the queue.
        join(Lane::RequestStart);
        join(Lane::RequestStart);
        queued(&gate, 2).await;
        let refused = |lane| {
            let gate = Arc::clone(&gate);
            async move {
                let run = gate.run(lane, |_| ());
                tokio::time::timeout(Duration::from_secs(5), run)
                    .await
                    .expect("no wait")
            }
        };
        assert!(matches!(
            refused(Lane::RequestStart).await,
            Err(KdfError::Busy)
        ));
        join(Lane::Interactive);
        join(Lane::Interactive);
        queued(&gate, 4).await;
        assert!(matches!(
            refused(Lane::Interactive).await,
            Err(KdfError::Busy)
        ));
        drop(held);
        assert!(waiting.join_all().await.iter().all(Result::is_ok));
        assert_eq!(lock(&gate.waiting).total, 0);
        assert_eq!(lock(&gate.stats).started, 5);
    }

    #[tokio::test]
    async fn a_caller_gives_up_after_the_wait_limit() {
        let gate = gate_of(1, Duration::from_millis(50));
        let held = hold(&gate, Lane::Interactive).await;
        for lane in [Lane::Interactive, Lane::RequestStart] {
            assert!(matches!(gate.run(lane, |_| ()).await, Err(KdfError::Busy)));
        }
        assert_eq!(lock(&gate.waiting).total, 0);
        assert_eq!(lock(&gate.stats).started, 1);
        drop(held);
        // The share a caller gave up on is free again.
        tokio::time::timeout(Duration::from_secs(10), async {
            while gate.run(Lane::RequestStart, |_| ()).await.is_err() {}
        })
        .await
        .expect("the place is free again");
    }

    #[tokio::test]
    async fn an_unused_place_is_free_again() {
        let gate = gate_of(4, Duration::from_millis(20));
        let free = |gate: &Gate| {
            (
                gate.slots.available_permits(),
                gate.request_start_share.available_permits(),
            )
        };
        let place = gate.admit(Lane::RequestStart).await.unwrap();
        assert_eq!(free(&gate), (3, 1));
        drop(place);
        assert_eq!(free(&gate), (4, 2));

        // A caller that goes away between taking the place and the job.
        for lane in [Lane::RequestStart, Lane::Interactive] {
            let (admitted, on_admit) = tokio::sync::oneshot::channel();
            let caller = tokio::spawn({
                let gate = Arc::clone(&gate);
                async move {
                    let place = gate.admit(lane).await;
                    let _ = admitted.send(());
                    std::future::pending::<()>().await;
                    drop(place);
                }
            });
            on_admit.await.unwrap();
            assert_eq!(gate.slots.available_permits(), 3);
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
            assert_eq!(free(&gate), (4, 2));
        }

        // A caller that goes away while it waits.
        let held = gate_of(1, Duration::from_secs(30));
        let place = held.admit(Lane::Interactive).await.unwrap();
        let caller = tokio::spawn({
            let gate = Arc::clone(&held);
            async move { gate.admit(Lane::RequestStart).await.map(drop) }
        });
        queued(&held, 1).await;
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        assert_eq!(lock(&held.waiting).total, 0);
        drop(place);
        assert_eq!(free(&held), (1, 1));
        assert_eq!(lock(&gate.stats).started, 0);
    }

    #[tokio::test]
    async fn a_place_stays_taken_when_the_caller_goes_away() {
        let gate = gate_of(1, Duration::from_millis(20));
        let (release, wait) = mpsc::channel::<()>();
        let (started, on_start) = tokio::sync::oneshot::channel();
        let caller = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move {
                gate.run(Lane::Interactive, move |_| {
                    let _ = started.send(());
                    let _ = wait.recv();
                })
                .await
            }
        });
        on_start.await.unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        assert!(matches!(
            gate.run(Lane::Interactive, |_| ()).await,
            Err(KdfError::Busy)
        ));
        drop(release);
    }
}
