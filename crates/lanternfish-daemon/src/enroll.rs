//! Enrolled principals: authentication (R124, `docs/design/team-eval.md`
//! §1.5).
//!
//! [`EnrolledTokens`] wraps the static token file's [`StaticTokens`] and
//! the store's enrolled rows. Every well-formed bearer goes through the
//! same steps, whatever it is:
//!
//! 1. **Refresh**, before the token is examined: on a dedicated read-only
//!    handle with a short busy timeout, `PRAGMA data_version`; when it
//!    moved, the enrollment epoch, key id and clock mark, and (when the
//!    epoch moved) every row and tombstone, in one short read transaction.
//!    Any failure answers [`AuthError::Unavailable`] and records nothing,
//!    so the next request tries again. No read transaction is held between
//!    requests.
//! 2. **Hash** the raw bearer twice: BLAKE3 for the file, the keyed MAC for
//!    the store. Nothing branches on its prefix, length or encoding.
//! 3. **Compare** against every file entry, every row and every tombstone
//!    with `ct_eq`, no early exit, each row's flags read whatever matched.
//! 4. **Decide** after the scan: exactly one live match and no other gives
//!    that principal; anything else is the one `Unauthorized`.
//! 5. **Count and log** the reason after the decision
//!    (`lf_auth_failures_total`; a rate-limited, non-blocking
//!    `revoked_token_used` event). These differ only for the holder of a
//!    refused token, who already knows the answer (review L1).
//!
//! No positive cache: a `revoke` committed before a request starts is seen
//! by it (T6). Rows whose active state does not verify under the key are
//! not loaded; with a store key id other than this key's, no enrolled row
//! authenticates.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lanternfish_scm::store::{
    EnrollKey, EnrollSnapshot, EnrolledRow, EnrolledState, Store, ct_eq32,
};
use lanternfish_server::principal::{
    AuthError, Authenticator, Principal, PrincipalId, PrincipalKind, StaticTokens,
};
use serde_json::Value;

use crate::config::LogLevel;

/// The authenticator's busy timeout on the store (**[T]**, §1.5).
pub const AUTH_BUSY_TIMEOUT: Duration = Duration::from_millis(250);

/// `revoked_token_used` events at most once per this many ms (**[T]**).
pub const REVOKED_LOG_INTERVAL_MS: i64 = 1000;

/// Refusals by reason (`lf_auth_failures_total{mode="static",reason}`),
/// beside the file's own `unknown_token` count.
#[derive(Debug, Default)]
pub struct EnrollCounters {
    pub revoked: AtomicU64,
    pub expired: AtomicU64,
    pub suspended: AtomicU64,
    pub ambiguous: AtomicU64,
}

impl EnrollCounters {
    /// `(reason, count)` in a fixed order.
    pub fn snapshot(&self) -> [(&'static str, u64); 4] {
        [
            ("revoked", self.revoked.load(Ordering::Relaxed)),
            ("expired", self.expired.load(Ordering::Relaxed)),
            ("suspended", self.suspended.load(Ordering::Relaxed)),
            ("ambiguous", self.ambiguous.load(Ordering::Relaxed)),
        ]
    }
}

/// What every authentication did, for the structural test of T5: the
/// same counts move by the same amounts for every well-formed bearer.
#[derive(Debug, Default)]
pub struct AuthSteps {
    pub refreshes: AtomicU64,
    pub hashes: AtomicU64,
    pub compares: AtomicU64,
    pub flag_reads: AtomicU64,
}

/// The clock (unix ms); a seam for tests.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// How the read handle is opened; a seam for tests.
pub type Opener = Arc<dyn Fn(&Path) -> lanternfish_scm::store::Result<Store> + Send + Sync>;

struct Entry {
    principal: Principal,
    token_mac: [u8; 32],
    expires_at: i64,
    state: EnrolledState,
    tombstoned: bool,
}

struct Loaded {
    epoch: u64,
    key_ok: bool,
    clock_hwm: i64,
    rows: Vec<Entry>,
    tombstones: Vec<[u8; 32]>,
}

#[derive(Default)]
struct Cache {
    store: Option<Store>,
    data_version: Option<i64>,
    loaded: Option<Loaded>,
}

/// Why a bearer was refused, chosen after the scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    Unknown,
    Revoked,
    Expired,
    Suspended,
    Ambiguous,
}

/// The authenticator of static mode with `auth.enrollment_key` set.
pub struct EnrolledTokens {
    file: StaticTokens,
    key: EnrollKey,
    key_id: [u8; 32],
    store_path: PathBuf,
    cache: Mutex<Cache>,
    counters: Arc<EnrollCounters>,
    steps: Arc<AuthSteps>,
    clock: Clock,
    opener: Opener,
    revoked_log: Option<std::sync::mpsc::SyncSender<String>>,
    revoked_last: AtomicI64,
}

impl std::fmt::Debug for EnrolledTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never a hash, MAC or key.
        f.debug_struct("EnrolledTokens")
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

impl EnrolledTokens {
    /// Over the token file `file`, the store at `store_path` and `key`.
    pub fn new(file: StaticTokens, key: EnrollKey, store_path: PathBuf) -> Self {
        let key_id = key.key_id();
        EnrolledTokens {
            file,
            key,
            key_id,
            store_path,
            cache: Mutex::new(Cache::default()),
            counters: Arc::new(EnrollCounters::default()),
            steps: Arc::new(AuthSteps::default()),
            clock: Arc::new(|| lanternfish_scm::model::UnixMillis::now().0),
            opener: Arc::new(|p: &Path| Store::open_read_only_with_timeout(p, AUTH_BUSY_TIMEOUT)),
            revoked_log: None,
            revoked_last: AtomicI64::new(i64::MIN),
        }
    }

    /// Count refusals into `c` (shared with the operator listener).
    #[must_use]
    pub fn with_counters(mut self, c: Arc<EnrollCounters>) -> Self {
        self.counters = c;
        self
    }

    /// Test seam: the clock.
    #[must_use]
    pub fn with_clock(mut self, c: Clock) -> Self {
        self.clock = c;
        self
    }

    /// Test seam: how the read handle is opened.
    #[must_use]
    pub fn with_opener(mut self, o: Opener) -> Self {
        self.opener = o;
        self
    }

    /// Send `revoked_token_used` events to the log through a bounded
    /// channel drained by its own thread (never blocks a request).
    #[must_use]
    pub fn with_event_log(mut self) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<String>(16);
        let spawned = std::thread::Builder::new()
            .name("enroll-log".into())
            .spawn(move || {
                while let Ok(p) = rx.recv() {
                    crate::log::event(
                        LogLevel::Warn,
                        "serve",
                        "revoked_token_used",
                        &[("principal", Value::from(p))],
                    );
                }
            });
        if spawned.is_ok() {
            self.revoked_log = Some(tx);
        }
        self
    }

    /// The step counters (tests).
    pub fn steps(&self) -> Arc<AuthSteps> {
        self.steps.clone()
    }

    /// The refusal counters.
    pub fn counters(&self) -> Arc<EnrollCounters> {
        self.counters.clone()
    }

    /// Whether the store's key id is this key's (read once; `None` when
    /// the store could not be read). For the start-up log.
    pub fn key_matches_store(&self) -> Option<bool> {
        let mut c = self.cache.lock().ok()?;
        self.refresh(&mut c).ok()?;
        c.loaded.as_ref().map(|l| l.key_ok)
    }

    /// Step 1: refresh on the dedicated read handle.
    fn refresh(&self, c: &mut Cache) -> Result<(), AuthError> {
        self.steps.refreshes.fetch_add(1, Ordering::Relaxed);
        if c.store.is_none() {
            let s = (self.opener)(&self.store_path).map_err(|_| AuthError::Unavailable)?;
            s.set_busy_timeout(AUTH_BUSY_TIMEOUT)
                .map_err(|_| AuthError::Unavailable)?;
            c.store = Some(s);
            c.data_version = None;
        }
        let store = c.store.as_mut().ok_or(AuthError::Unavailable)?;
        let dv = match store.data_version() {
            Ok(v) => v,
            Err(_) => {
                // A broken handle is reopened next time.
                c.store = None;
                return Err(AuthError::Unavailable);
            }
        };
        if c.loaded.is_some() && c.data_version == Some(dv) {
            return Ok(());
        }
        let had = c.loaded.as_ref().map(|l| l.epoch);
        let (snap, reloaded) = store
            .load_enrolled(|e| had != Some(e))
            .map_err(|_| AuthError::Unavailable)?;
        let mine = &self.key_id;
        let key_ok = snap.key_id.is_none_or(|k| ct_eq32(&k, mine));
        let hwm = snap.clock_hwm.unwrap_or(i64::MIN);
        if reloaded {
            c.loaded = Some(self.build(snap, key_ok, hwm));
        } else if let Some(l) = c.loaded.as_mut() {
            l.key_ok = key_ok;
            l.clock_hwm = hwm;
        }
        // Recorded only once everything above succeeded (review M4).
        c.data_version = Some(dv);
        Ok(())
    }

    fn build(&self, snap: EnrollSnapshot, key_ok: bool, hwm: i64) -> Loaded {
        let mut rows = Vec::with_capacity(snap.rows.len());
        for r in snap.rows {
            // An active row that does not verify (bad prefix or MAC) is
            // not loaded (T4).
            if r.state == EnrolledState::Active && !r.sound(&self.key) {
                continue;
            }
            rows.push(entry(r));
        }
        Loaded {
            epoch: snap.epoch,
            key_ok,
            clock_hwm: hwm,
            rows,
            tombstones: snap.tombstones,
        }
    }

    /// Steps 2 to 4; the decision and its reason.
    fn decide(&self, l: &Loaded, bearer: &str) -> Result<Principal, Refusal> {
        let h: [u8; 32] = *blake3::hash(bearer.as_bytes()).as_bytes();
        let mac = self.key.token_mac(bearer);
        self.steps.hashes.fetch_add(2, Ordering::Relaxed);
        let (n_file, file_p) = self.file.scan(&h);
        self.steps
            .compares
            .fetch_add(self.file.len() as u64, Ordering::Relaxed);
        let at = (self.clock)().max(l.clock_hwm);
        let (mut live, mut live_i) = (0usize, None);
        let (mut dead, mut revoked, mut suspended, mut expired) = (0usize, false, false, false);
        // Counted per iteration, so an early exit shows in the steps (T5).
        let (mut compared, mut flags) = (0u64, 0u64);
        for (i, e) in l.rows.iter().enumerate() {
            let m = ct_eq32(&e.token_mac, &mac);
            compared += 1;
            flags += 1;
            // Every flag is read on every row, whatever matched.
            let active = e.state == EnrolledState::Active;
            let unexpired = e.expires_at > at;
            let is_revoked = e.state == EnrolledState::Revoked || e.tombstoned;
            let is_suspended = e.state == EnrolledState::Suspended;
            let ok = l.key_ok & active & unexpired & !e.tombstoned;
            live += usize::from(m & ok);
            if m & ok {
                live_i = Some(i);
            }
            dead += usize::from(m & !ok);
            revoked |= m & is_revoked;
            suspended |= m & !is_revoked & is_suspended;
            expired |= m & !is_revoked & !is_suspended & !unexpired;
        }
        let mut tomb = false;
        for t in &l.tombstones {
            tomb |= ct_eq32(t, &mac);
            compared += 1;
        }
        self.steps.compares.fetch_add(compared, Ordering::Relaxed);
        self.steps.flag_reads.fetch_add(flags, Ordering::Relaxed);
        // The decision, after the whole scan.
        let matches = n_file + live + dead;
        if matches > 1 || (n_file > 0 && (live + dead) > 0) {
            return Err(Refusal::Ambiguous);
        }
        if n_file == 1 && !tomb {
            return file_p.cloned().ok_or(Refusal::Unknown);
        }
        if live == 1 && !tomb {
            return live_i
                .map(|i| l.rows[i].principal.clone())
                .ok_or(Refusal::Unknown);
        }
        Err(if revoked || tomb {
            Refusal::Revoked
        } else if suspended {
            Refusal::Suspended
        } else if expired {
            Refusal::Expired
        } else if dead > 0 {
            // A row refused for the key id alone.
            Refusal::Suspended
        } else {
            Refusal::Unknown
        })
    }

    /// Step 5.
    fn count(&self, r: Refusal, bearer: &str, l: &Loaded) {
        match r {
            Refusal::Unknown => self.file.count_refused(),
            Refusal::Revoked => {
                self.counters.revoked.fetch_add(1, Ordering::Relaxed);
                self.log_revoked(bearer, l);
            }
            Refusal::Expired => {
                self.counters.expired.fetch_add(1, Ordering::Relaxed);
            }
            Refusal::Suspended => {
                self.counters.suspended.fetch_add(1, Ordering::Relaxed);
            }
            Refusal::Ambiguous => {
                self.counters.ambiguous.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// A rate-limited, non-blocking `revoked_token_used` naming the
    /// principal (never the token).
    fn log_revoked(&self, bearer: &str, l: &Loaded) {
        let Some(tx) = &self.revoked_log else {
            return;
        };
        let now = (self.clock)();
        let last = self.revoked_last.load(Ordering::Relaxed);
        if now.saturating_sub(last) < REVOKED_LOG_INTERVAL_MS
            || self
                .revoked_last
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        let mac = self.key.token_mac(bearer);
        let who = l
            .rows
            .iter()
            .find(|e| ct_eq32(&e.token_mac, &mac))
            .map(|e| e.principal.id.as_str().to_string())
            .unwrap_or_else(|| "(rotated token)".into());
        let _ = tx.try_send(who);
    }

    /// The decision for `bearer` with the reason (tests).
    pub fn authenticate_with_reason(&self, bearer: &str) -> Result<Principal, AuthOutcome> {
        let mut c = self.cache.lock().map_err(|_| AuthOutcome::Unavailable)?;
        self.refresh(&mut c).map_err(|_| AuthOutcome::Unavailable)?;
        let l = c.loaded.as_ref().ok_or(AuthOutcome::Unavailable)?;
        match self.decide(l, bearer) {
            Ok(p) => Ok(p),
            Err(r) => {
                self.count(r, bearer, l);
                Err(AuthOutcome::Refused(r))
            }
        }
    }
}

/// [`EnrolledTokens::authenticate_with_reason`]'s failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthOutcome {
    Unavailable,
    Refused(Refusal),
}

fn entry(r: EnrolledRow) -> Entry {
    Entry {
        principal: Principal {
            display: r.display.clone(),
            id: PrincipalId::new(r.principal_id.clone()),
            kind: if r.kind == "service" {
                PrincipalKind::Service
            } else {
                PrincipalKind::User
            },
            restriction: None,
            token_expires_at: None,
        },
        token_mac: r.token_mac,
        expires_at: r.expires_at,
        state: r.state,
        tombstoned: r.tombstoned,
    }
}

impl Authenticator for EnrolledTokens {
    fn authenticate(&self, bearer: &str) -> Result<Principal, AuthError> {
        match self.authenticate_with_reason(bearer) {
            Ok(p) => Ok(p),
            Err(AuthOutcome::Unavailable) => Err(AuthError::Unavailable),
            Err(AuthOutcome::Refused(_)) => Err(AuthError::Unauthorized),
        }
    }

    fn principal_expiry(&self, p: &PrincipalId) -> Option<i64> {
        let c = self.cache.lock().ok()?;
        let l = c.loaded.as_ref()?;
        l.rows
            .iter()
            .find(|e| e.state == EnrolledState::Active && e.principal.id == *p)
            .map(|e| e.expires_at)
    }
}
