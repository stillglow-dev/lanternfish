//! Snapshot leases and tokens (design §7.3, D20).
//!
//! - **Token**: `lfs1.` + 128 random bits, base64url. An opaque key into the
//!   server-side table; it embeds no generation, ref tips or fingerprint.
//! - **The lease pins data, never permissions.** The view is recomputed on
//!   every call against the pinned snapshot (the core does this).
//! - **Keyed by (principal, view generation)**, never by internal
//!   generation, so a private-only publish does not mint bob a new token.
//!   Without a token, a principal's lease with the current view generation
//!   is reused and its pin moved forward to the newest snapshot (safe:
//!   equal view generations give identical visible answers).
//! - **Expiry**: idle TTL, renewed on every use. At most
//!   `per_principal_cap` leases per principal; opening one more evicts that
//!   principal's least recently used lease. There is **no global cap**: it
//!   would make one principal's leases depend on others' activity.
//! - **One error** for expired, evicted, unknown, foreign-principal,
//!   garbage and pre-restart tokens: [`ToolError::snapshot_expired`].
//! - Expired entries are purged on every issue and lookup, so their pins
//!   (`Arc`s) drop promptly.
//!
//! **Cursors** (design §17.1, for paging tools such as S14's
//! `compare_revisions`) live inside their lease:
//!
//! - A cursor token is `lfc1.` + 128 random bits, base64url. It embeds
//!   nothing; the server keeps `{tool, args_digest, resume}` under the lease,
//!   at most [`CURSORS_PER_LEASE`] per lease (LRU).
//! - A cursor resolves only through a lease of the calling principal, and
//!   expires, or is evicted, with it. A lookup scans only the caller's own
//!   leases, so a foreign cursor is never found, renewed or disturbed.
//! - Unknown, garbage, foreign, evicted and expired cursors all give
//!   [`ToolError::snapshot_expired`].
//! - Only a live cursor of the caller can give `invalid_argument`: when it
//!   was issued for another tool or other arguments, or when the call also
//!   names a `snapshot` other than the cursor's own lease token. The
//!   snapshot string is compared with that token, never looked up, so the
//!   check reveals nothing about other leases.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use rand::RngCore;

use crate::clock::Clock;
use crate::error::ToolError;
use crate::principal::PrincipalId;

/// Token prefix (version 1).
pub const TOKEN_PREFIX: &str = "lfs1.";

/// Cursor token prefix (version 1).
pub const CURSOR_PREFIX: &str = "lfc1.";

/// Most cursors one lease holds; the least recently used is evicted [T].
pub const CURSORS_PER_LEASE: usize = 16;

type StoredLines =
    crate::history::spill::StoredRun<lanternfish_core::git::history::spill::SpilledLines>;

/// A retained `line_history` run and its first page's merge-side check
/// (`None`: the check failed, disclosed with no count).
pub(crate) type LineRun = (
    Arc<StoredLines>,
    Option<lanternfish_core::git::history::MergeSides>,
);

/// All page tokens from one history search share its idle and absolute
/// clocks and its retained runs (spill), including when the reader branches
/// from an earlier page. The branches do not each own the runs: the chain's
/// spill is released when any branch reaches its last page, and on any error
/// while a page of it is served (a deadline included), so a sibling branch
/// then answers `snapshot_expired` with `CHAIN_ENDED`, never a short page
/// (review C-L4: honest, if less than a shared lifetime). Separate searches
/// on the same snapshot can expire independently.
#[derive(Debug)]
pub(crate) struct HistoryChain {
    run: Mutex<Option<Arc<crate::history::spill::StoredRun>>>,
    pub(crate) search: Mutex<Option<Arc<crate::history::spill::SearchSpill>>>,
    /// The line run, with the merge-side check of its first page (R123
    /// review M3: computed once, repeated on later pages).
    lines: Mutex<Option<LineRun>>,
    started: SystemTime,
    last_page: Mutex<SystemTime>,
    idle: Duration,
    absolute: Duration,
}

impl HistoryChain {
    pub(crate) fn new(started: SystemTime, idle: Duration, absolute: Duration) -> Arc<Self> {
        Arc::new(Self {
            started,
            last_page: Mutex::new(started),
            run: Mutex::default(),
            search: Mutex::default(),
            lines: Mutex::default(),
            idle,
            absolute,
        })
    }

    pub(crate) fn run(&self) -> Option<Arc<crate::history::spill::StoredRun>> {
        self.run.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn set_run(&self, run: Option<Arc<crate::history::spill::StoredRun>>) {
        *self.run.lock().unwrap_or_else(|e| e.into_inner()) = run;
    }

    pub(crate) fn line_run(&self) -> Option<LineRun> {
        self.lines.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(crate) fn set_line_run(&self, run: Option<LineRun>) {
        *self.lines.lock().unwrap_or_else(|e| e.into_inner()) = run;
    }

    fn live(&self, now: SystemTime, renew: bool) -> bool {
        let mut last = self.last_page.lock().unwrap_or_else(|e| e.into_inner());
        let live = now.duration_since(self.started).unwrap_or_default() < self.absolute
            && now.duration_since(*last).unwrap_or_default() < self.idle;
        if live && renew {
            *last = (*last).max(now);
        }
        live
    }
}

/// What a cursor remembers, server-side.
#[derive(Debug, Clone)]
struct Cursor {
    history: Option<Arc<HistoryChain>>,
    tool: &'static str,
    args_digest: [u8; 32],
    resume: String,
    used: u64,
}

/// Lease limits. All **[T]** (to be tuned).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaseConfig {
    /// Idle time-to-live, renewed on every use.
    pub ttl: Duration,
    /// Open leases per principal.
    pub per_principal_cap: usize,
}

impl Default for LeaseConfig {
    fn default() -> Self {
        LeaseConfig {
            ttl: Duration::from_secs(30 * 60),
            per_principal_cap: 4,
        }
    }
}

#[derive(Debug)]
struct Entry<T> {
    principal: PrincipalId,
    view_gen: String,
    payload: T,
    expires: SystemTime,
    /// Use order (LRU), from a counter: a fixed test clock cannot order
    /// uses.
    used: u64,
    /// Ordinary leases can be purged without walking their cursors.
    has_history: bool,
    /// This lease's cursors, by cursor token.
    cursors: HashMap<String, Cursor>,
}

#[derive(Debug)]
struct State<T> {
    by_token: HashMap<String, Entry<T>>,
    tick: u64,
}

/// What [`LeaseTable::resume`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resumed<T> {
    /// The pinned payload.
    pub payload: T,
    /// The view generation the lease was keyed by.
    pub view_gen: String,
}

/// What [`LeaseTable::resume_cursor`] returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumedCursor<T> {
    /// The lease's pinned payload.
    pub payload: T,
    /// The view generation the lease was keyed by.
    pub view_gen: String,
    /// The lease token the cursor belongs to.
    pub lease: String,
    /// Where to resume.
    pub resume: String,
}

/// The lease table, generic over the pinned payload (the server pins
/// `Arc<dyn IndexSnapshot>`; tests pin anything).
#[derive(Debug)]
pub struct LeaseTable<T> {
    cfg: LeaseConfig,
    clock: Arc<dyn Clock>,
    state: Mutex<State<T>>,
}

/// 22-character base64url (no padding) of 16 bytes.
fn b64url(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = match c.len() {
            3 => (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8) | u32::from(c[2]),
            2 => (u32::from(c[0]) << 16) | (u32::from(c[1]) << 8),
            _ => u32::from(c[0]) << 16,
        };
        let chars = c.len() + 1;
        for i in 0..chars {
            out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

fn random_token(prefix: &str) -> String {
    let mut b = [0u8; 16];
    rand::rng().fill_bytes(&mut b);
    format!("{prefix}{}", b64url(&b))
}

fn new_token() -> String {
    random_token(TOKEN_PREFIX)
}

impl<T: Clone> LeaseTable<T> {
    /// An empty table.
    pub fn new(cfg: LeaseConfig, clock: Arc<dyn Clock>) -> Self {
        LeaseTable {
            cfg,
            clock,
            state: Mutex::new(State {
                by_token: HashMap::new(),
                tick: 0,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Drop expired leases and dead cursors.
    ///
    /// A lease past its TTL is kept while one of its history cursors is
    /// live, up to the chain's absolute age (`cursor_max_age_abs`, 6 h by
    /// default). Until then (review C-L5, documented, not changed):
    /// - it still counts toward `per_principal_cap` in [`Self::issue`], so
    ///   it can make a newer lease the least recently used one evicted, or
    ///   be evicted itself (dropping its chains and their spills);
    /// - its snapshot stays pinned, so an old view generation's segments
    ///   stay open;
    /// - its token answers `snapshot_expired` to a call that names it as
    ///   `snapshot`: only its history cursors resume.
    ///
    /// TODO(history S5 review C-L5): stop counting such a lease toward the
    /// cap. That needs a bound of its own on the generations one principal
    /// can pin through history cursors (read_commit chains hold no spill, so
    /// the spill caps do not bound them).
    fn purge(st: &mut State<T>, now: SystemTime) {
        st.by_token.retain(|_, e| {
            let lease_live = e.expires > now;
            if !e.has_history {
                return lease_live;
            }
            e.has_history = false;
            e.cursors.retain(|_, c| match &c.history {
                Some(chain) => {
                    let live = chain.live(now, false);
                    e.has_history |= live;
                    live
                }
                None => lease_live,
            });
            lease_live || !e.cursors.is_empty()
        });
    }

    /// A call without a token: reuse the principal's lease for `view_gen`
    /// (moving its pin forward to `payload`), or open a new one. Returns the
    /// token.
    pub fn issue(&self, principal: &PrincipalId, view_gen: &str, payload: T) -> String {
        let now = self.clock.now();
        let mut st = self.lock();
        Self::purge(&mut st, now);
        st.tick += 1;
        let tick = st.tick;
        let expires = now + self.cfg.ttl;
        if let Some((tok, e)) = st
            .by_token
            .iter_mut()
            .find(|(_, e)| &e.principal == principal && e.view_gen == view_gen && e.expires > now)
        {
            e.payload = payload;
            e.expires = expires;
            e.used = tick;
            return tok.clone();
        }
        // Evict this principal's least recently used leases down to cap - 1.
        loop {
            let mine: Vec<(&String, u64)> = st
                .by_token
                .iter()
                .filter(|(_, e)| &e.principal == principal)
                .map(|(t, e)| (t, e.used))
                .collect();
            if mine.len() < self.cfg.per_principal_cap.max(1) {
                break;
            }
            let lru = mine
                .into_iter()
                .min_by_key(|(_, u)| *u)
                .map(|(t, _)| t.clone());
            match lru {
                Some(t) => {
                    st.by_token.remove(&t);
                }
                None => break,
            }
        }
        let mut tok = new_token();
        while st.by_token.contains_key(&tok) {
            tok = new_token();
        }
        st.by_token.insert(
            tok.clone(),
            Entry {
                principal: principal.clone(),
                view_gen: view_gen.to_string(),
                payload,
                expires,
                used: tick,
                has_history: false,
                cursors: HashMap::new(),
            },
        );
        tok
    }

    /// A call with a token: the pinned payload, with the TTL renewed. Any
    /// failure is the single `snapshot_expired` error. A token held by
    /// another principal is treated exactly like an unknown one (and is left
    /// untouched for its owner).
    pub fn resume(&self, principal: &PrincipalId, token: &str) -> Result<Resumed<T>, ToolError> {
        let now = self.clock.now();
        let mut st = self.lock();
        Self::purge(&mut st, now);
        st.tick += 1;
        let tick = st.tick;
        match st.by_token.get_mut(token) {
            Some(e) if &e.principal == principal && e.expires > now => {
                e.expires = now + self.cfg.ttl;
                e.used = tick;
                Ok(Resumed {
                    payload: e.payload.clone(),
                    view_gen: e.view_gen.clone(),
                })
            }
            _ => Err(ToolError::snapshot_expired()),
        }
    }

    /// Store a cursor under the caller's live lease `lease` and return its
    /// `lfc1.` token. The lease's TTL is renewed. A lease that is not the
    /// caller's, or not live, is `snapshot_expired`. Past
    /// [`CURSORS_PER_LEASE`], the lease's least recently used cursor is
    /// evicted.
    pub fn put_cursor(
        &self,
        principal: &PrincipalId,
        lease: &str,
        tool: &'static str,
        args_digest: [u8; 32],
        resume: String,
    ) -> Result<String, ToolError> {
        self.put_page(principal, lease, tool, args_digest, resume, None)
    }

    pub(crate) fn put_page(
        &self,
        principal: &PrincipalId,
        lease: &str,
        tool: &'static str,
        args_digest: [u8; 32],
        resume: String,
        history: Option<Arc<HistoryChain>>,
    ) -> Result<String, ToolError> {
        let now = self.clock.now();
        let mut st = self.lock();
        Self::purge(&mut st, now);
        st.tick += 1;
        let tick = st.tick;
        let mut tok = random_token(CURSOR_PREFIX);
        while st.by_token.values().any(|e| e.cursors.contains_key(&tok)) {
            tok = random_token(CURSOR_PREFIX);
        }
        let Some(e) = st
            .by_token
            .get_mut(lease)
            .filter(|e| &e.principal == principal)
        else {
            return Err(ToolError::snapshot_expired());
        };
        if !history
            .as_ref()
            .map_or(e.expires > now, |chain| chain.live(now, true))
        {
            return Err(ToolError::snapshot_expired());
        }
        // A live history cursor can outlast its ordinary snapshot token.
        // Paging that chain must not revive the expired ordinary token.
        if e.expires > now {
            e.expires = now + self.cfg.ttl;
        }
        e.used = tick;
        while e.cursors.len() >= CURSORS_PER_LEASE {
            let lru = e
                .cursors
                .iter()
                .min_by_key(|(_, c)| c.used)
                .map(|(t, _)| t.clone());
            match lru {
                Some(t) => {
                    e.cursors.remove(&t);
                }
                None => break,
            }
        }
        e.has_history |= history.is_some();
        e.cursors.insert(
            tok.clone(),
            Cursor {
                history,
                tool,
                args_digest,
                resume,
                used: tick,
            },
        );
        Ok(tok)
    }

    /// Forget the caller's cursor `cursor` (a page that `on_incomplete:
    /// "error"` refused, R92: its cursor is never handed out). Another
    /// principal's cursor, an unknown or a garbage token: nothing.
    pub fn forget_cursor(&self, principal: &PrincipalId, cursor: &str) {
        let mut st = self.lock();
        for e in st.by_token.values_mut() {
            if &e.principal == principal && e.cursors.remove(cursor).is_some() {
                break;
            }
        }
    }

    /// Resolve a cursor of the caller. `snapshot` is the call's own
    /// `snapshot` argument, if any: it must be the cursor's lease token.
    /// On success the lease's TTL is renewed.
    ///
    /// - Not found among the caller's live leases (unknown, garbage,
    ///   foreign, evicted, expired): `snapshot_expired`.
    /// - Found, but for another tool or other arguments, or with a
    ///   different `snapshot`: `invalid_argument`.
    pub fn resume_cursor(
        &self,
        principal: &PrincipalId,
        cursor: &str,
        tool: &'static str,
        args_digest: &[u8; 32],
        snapshot: Option<&str>,
    ) -> Result<ResumedCursor<T>, ToolError> {
        self.resume_page(principal, cursor, tool, args_digest, snapshot)
            .map(|(page, _)| page)
    }

    pub(crate) fn resume_page(
        &self,
        principal: &PrincipalId,
        cursor: &str,
        tool: &'static str,
        args_digest: &[u8; 32],
        snapshot: Option<&str>,
    ) -> Result<(ResumedCursor<T>, Option<Arc<HistoryChain>>), ToolError> {
        let now = self.clock.now();
        let mut st = self.lock();
        Self::purge(&mut st, now);
        st.tick += 1;
        let tick = st.tick;
        let found = st
            .by_token
            .iter_mut()
            .filter(|(_, e)| &e.principal == principal)
            .find(|(_, e)| e.cursors.contains_key(cursor));
        let Some((lease, e)) = found else {
            return Err(ToolError::snapshot_expired());
        };
        if snapshot.is_some_and(|s| s != lease.as_str()) {
            return Err(ToolError::new(crate::error::ErrorCode::InvalidArgument)
                .detail("cursor and snapshot name different leases")
                .hint("a cursor implies its snapshot; drop snapshot"));
        }
        let lease = lease.clone();
        let c = e.cursors.get_mut(cursor).ok_or_else(ToolError::internal)?;
        if c.tool != tool || &c.args_digest != args_digest {
            return Err(ToolError::new(crate::error::ErrorCode::InvalidArgument)
                .detail("cursor belongs to another call")
                .hint("repeat without cursor"));
        }
        if let Some(chain) = &c.history {
            chain.live(now, true); // purge above checked this chain at the same instant.
        }
        let history = c.history.clone();
        c.used = tick;
        let resume = c.resume.clone();
        if e.expires > now {
            e.expires = now + self.cfg.ttl;
        }
        e.used = tick;
        Ok((
            ResumedCursor {
                payload: e.payload.clone(),
                view_gen: e.view_gen.clone(),
                lease,
                resume,
            },
            history,
        ))
    }

    /// Drop every expired lease (and its cursors) now, releasing what it
    /// pins. Expiry is otherwise applied lazily, on the next access to the
    /// table, so an idle server would keep an expired lease's generation
    /// (and its segments on disk) indefinitely. A swept token answers
    /// `snapshot_expired`, exactly like one purged lazily. Returns the
    /// number of leases dropped.
    pub fn sweep(&self) -> usize {
        let now = self.clock.now();
        let mut st = self.lock();
        let before = st.by_token.len();
        Self::purge(&mut st, now);
        before - st.by_token.len()
    }

    /// Drop every lease (a provenance change, design
    /// `serving-incremental.md` §5.2). Returns the number dropped.
    pub fn clear(&self) -> usize {
        let mut st = self.lock();
        let n = st.by_token.len();
        st.by_token.clear();
        n
    }

    /// Open leases (after purging expired ones).
    pub fn len(&self) -> usize {
        let now = self.clock.now();
        let mut st = self.lock();
        Self::purge(&mut st, now);
        st.by_token.len()
    }

    /// No open leases.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;

    fn table(clock: Arc<ManualClock>) -> LeaseTable<u32> {
        LeaseTable::new(LeaseConfig::default(), clock)
    }

    fn pid(s: &str) -> PrincipalId {
        PrincipalId::new(s)
    }

    #[test]
    fn reusing_a_snapshot_cannot_extend_a_history_chains_idle_time() {
        let clock = Arc::new(ManualClock::fixed());
        let t = table(clock.clone());
        let bob = pid("bob");
        let lease = t.issue(&bob, "view", 1);
        let chain = HistoryChain::new(clock.now(), Duration::from_secs(5), Duration::from_secs(60));
        let history = t
            .put_page(
                &bob,
                &lease,
                "list_commits",
                [1; 32],
                "one".into(),
                Some(chain),
            )
            .unwrap();
        let ordinary = t
            .put_cursor(&bob, &lease, "compare_revisions", [2; 32], "two".into())
            .unwrap();
        clock.advance(Duration::from_secs(4));
        assert_eq!(t.issue(&bob, "view", 1), lease);
        clock.advance(Duration::from_secs(1));
        assert!(
            t.resume_cursor(&bob, &history, "list_commits", &[1; 32], None)
                .is_err()
        );
        assert!(
            t.resume_cursor(&bob, &ordinary, "compare_revisions", &[2; 32], None)
                .is_ok()
        );
    }

    #[test]
    fn b64url_known_vectors() {
        assert_eq!(b64url(b""), "");
        assert_eq!(b64url(b"f"), "Zg");
        assert_eq!(b64url(b"fo"), "Zm8");
        assert_eq!(b64url(b"foo"), "Zm9v");
        assert_eq!(b64url(&[0xfb, 0xff]), "-_8");
        assert_eq!(b64url(&[0u8; 16]).len(), 22);
    }

    #[test]
    fn tokens_are_opaque_and_unique() {
        let c = Arc::new(ManualClock::fixed());
        let t = table(c);
        let a = t.issue(&pid("bob"), "v1:a", 1);
        let b = t.issue(&pid("bob"), "v1:b", 2);
        assert_ne!(a, b);
        for tok in [&a, &b] {
            assert!(tok.starts_with(TOKEN_PREFIX));
            assert_eq!(tok.len(), TOKEN_PREFIX.len() + 22);
            assert!(!tok.contains("v1:"));
        }
    }

    #[test]
    fn same_view_generation_reuses_and_moves_the_pin_forward() {
        let c = Arc::new(ManualClock::fixed());
        let t = table(c);
        let a = t.issue(&pid("bob"), "v1:g", 1);
        // A private-only publish: new internal snapshot, same view.
        let b = t.issue(&pid("bob"), "v1:g", 2);
        assert_eq!(a, b);
        assert_eq!(t.resume(&pid("bob"), &a).unwrap().payload, 2);
        assert_eq!(t.len(), 1);
        // Another principal with the same view gets its own lease.
        let c2 = t.issue(&pid("carol"), "v1:g", 2);
        assert_ne!(a, c2);
    }

    #[test]
    fn resume_pins_and_renews() {
        let c = Arc::new(ManualClock::fixed());
        let t = table(c.clone());
        let a = t.issue(&pid("bob"), "v1:g", 1);
        // Keep using it past the original TTL: each use renews.
        for _ in 0..5 {
            c.advance(Duration::from_secs(20 * 60));
            assert_eq!(t.resume(&pid("bob"), &a).unwrap().payload, 1);
        }
        assert_eq!(t.resume(&pid("bob"), &a).unwrap().view_gen, "v1:g");
    }

    #[test]
    fn every_failure_is_the_same_error() {
        let c = Arc::new(ManualClock::fixed());
        let t = table(c.clone());
        let expired = t.issue(&pid("bob"), "v1:old", 1);
        c.advance(Duration::from_secs(30 * 60));
        let alices = t.issue(&pid("alice"), "v1:g", 1);
        let mut evicted = String::new();
        for i in 0..5 {
            let tok = t.issue(&pid("bob"), &format!("v1:{i}"), i);
            if i == 0 {
                evicted = tok;
            }
        }
        let cases = [
            expired.as_str(),
            evicted.as_str(),
            alices.as_str(),
            "lfs1.AAAAAAAAAAAAAAAAAAAAAA",
            "garbage",
            "",
            "v1:g",
        ];
        let want = serde_json::to_string(&ToolError::snapshot_expired().to_json()).unwrap();
        for tok in cases {
            let e = t.resume(&pid("bob"), tok).unwrap_err();
            assert_eq!(
                serde_json::to_string(&e.to_json()).unwrap(),
                want,
                "{tok:?}"
            );
        }
        assert_eq!(
            want,
            r#"{"error":{"code":"snapshot_expired","hint":"retry without snapshot to pin the current state"}}"#
        );
        // Bob's probe did not disturb alice's lease.
        assert_eq!(t.resume(&pid("alice"), &alices).unwrap().payload, 1);
    }

    #[test]
    fn cap_is_per_principal_lru() {
        let c = Arc::new(ManualClock::fixed());
        let t = table(c);
        let toks: Vec<String> = (0..4)
            .map(|i| t.issue(&pid("bob"), &format!("v1:{i}"), i))
            .collect();
        // Touch lease 0 so lease 1 is the LRU.
        t.resume(&pid("bob"), &toks[0]).unwrap();
        // Alice's activity never evicts bob's leases.
        for i in 0..10 {
            t.issue(&pid("alice"), &format!("v1:a{i}"), i);
        }
        for tok in &toks {
            assert!(t.resume(&pid("bob"), tok).is_ok());
        }
        t.resume(&pid("bob"), &toks[0]).unwrap();
        t.issue(&pid("bob"), "v1:new", 9);
        assert!(t.resume(&pid("bob"), &toks[0]).is_ok());
        assert!(t.resume(&pid("bob"), &toks[1]).is_err());
        assert_eq!(t.len(), 4 + 4);
    }

    #[test]
    fn expired_pins_are_dropped() {
        let c = Arc::new(ManualClock::fixed());
        let t: LeaseTable<Arc<u32>> = LeaseTable::new(LeaseConfig::default(), c.clone());
        let pin = Arc::new(7u32);
        t.issue(&pid("bob"), "v1:g", pin.clone());
        assert_eq!(Arc::strong_count(&pin), 2);
        c.advance(Duration::from_secs(31 * 60));
        assert!(t.is_empty());
        assert_eq!(Arc::strong_count(&pin), 1);
    }

    const D1: [u8; 32] = [1; 32];
    const D2: [u8; 32] = [2; 32];

    fn code(e: &ToolError) -> String {
        serde_json::to_string(&e.to_json()).unwrap()
    }

    #[test]
    fn cursors_resolve_through_their_own_lease() {
        let c = Arc::new(ManualClock::fixed());
        let t = table(c.clone());
        let lease = t.issue(&pid("bob"), "v1:g", 1);
        let cur = t
            .put_cursor(&pid("bob"), &lease, "compare_revisions", D1, "a/b".into())
            .unwrap();
        assert!(cur.starts_with(CURSOR_PREFIX));
        assert_eq!(cur.len(), CURSOR_PREFIX.len() + 22);
        assert!(!cur.contains(&lease[TOKEN_PREFIX.len()..]));
        let r = t
            .resume_cursor(&pid("bob"), &cur, "compare_revisions", &D1, None)
            .unwrap();
        assert_eq!((r.payload, r.view_gen.as_str()), (1, "v1:g"));
        assert_eq!(
            (r.lease.as_str(), r.resume.as_str()),
            (lease.as_str(), "a/b")
        );
        // Naming its own lease as the snapshot is fine.
        assert!(
            t.resume_cursor(&pid("bob"), &cur, "compare_revisions", &D1, Some(&lease))
                .is_ok()
        );
        // Using a cursor renews its lease.
        for _ in 0..5 {
            c.advance(Duration::from_secs(20 * 60));
            assert!(
                t.resume_cursor(&pid("bob"), &cur, "compare_revisions", &D1, None)
                    .is_ok()
            );
        }
        assert!(t.resume(&pid("bob"), &lease).is_ok());
        // Storing under a lease that is not the caller's is expired.
        let alices = t.issue(&pid("alice"), "v1:g", 1);
        let e = t
            .put_cursor(&pid("bob"), &alices, "compare_revisions", D1, "x".into())
            .unwrap_err();
        assert_eq!(code(&e), code(&ToolError::snapshot_expired()));
    }

    /// R92 (review nit 1): a page error mode refused never hands out its
    /// cursor, so it is forgotten; only the caller's own, only that one.
    #[test]
    fn a_forgotten_cursor_is_snapshot_expired() {
        let c = Arc::new(ManualClock::fixed());
        let t = table(c);
        let tool = "compare_revisions";
        let lease = t.issue(&pid("bob"), "v1:g", 1);
        let a = t
            .put_cursor(&pid("bob"), &lease, tool, D1, "a".into())
            .unwrap();
        let b = t
            .put_cursor(&pid("bob"), &lease, tool, D1, "b".into())
            .unwrap();
        // Another principal cannot forget it.
        t.forget_cursor(&pid("alice"), &a);
        assert!(t.resume_cursor(&pid("bob"), &a, tool, &D1, None).is_ok());
        t.forget_cursor(&pid("bob"), &a);
        let e = t
            .resume_cursor(&pid("bob"), &a, tool, &D1, None)
            .unwrap_err();
        assert_eq!(code(&e), code(&ToolError::snapshot_expired()));
        assert!(t.resume_cursor(&pid("bob"), &b, tool, &D1, None).is_ok());
        assert!(t.resume(&pid("bob"), &lease).is_ok(), "the lease stays");
        // Unknown and garbage tokens are a no-op.
        t.forget_cursor(&pid("bob"), "lfc1.AAAAAAAAAAAAAAAAAAAAAA");
        t.forget_cursor(&pid("bob"), "");
    }

    #[test]
    fn every_cursor_failure_is_snapshot_expired() {
        let c = Arc::new(ManualClock::fixed());
        let t = table(c.clone());
        let tool = "compare_revisions";
        // Expired with its lease.
        let l0 = t.issue(&pid("bob"), "v1:old", 0);
        let expired = t
            .put_cursor(&pid("bob"), &l0, tool, D1, "x".into())
            .unwrap();
        c.advance(Duration::from_secs(31 * 60));
        // Alice's live cursor.
        let la = t.issue(&pid("alice"), "v1:g", 1);
        let alices = t
            .put_cursor(&pid("alice"), &la, tool, D1, "x".into())
            .unwrap();
        // Evicted with its lease (per-principal cap 4).
        let l1 = t.issue(&pid("bob"), "v1:0", 1);
        let evicted = t
            .put_cursor(&pid("bob"), &l1, tool, D1, "x".into())
            .unwrap();
        for i in 1..5 {
            t.issue(&pid("bob"), &format!("v1:{i}"), i);
        }
        // Evicted from a full lease (LRU of 16).
        let l2 = t.issue(&pid("bob"), "v1:full", 2);
        let first = t
            .put_cursor(&pid("bob"), &l2, tool, D1, "0".into())
            .unwrap();
        for i in 1..=CURSORS_PER_LEASE {
            t.put_cursor(&pid("bob"), &l2, tool, D1, i.to_string())
                .unwrap();
        }
        let want = code(&ToolError::snapshot_expired());
        for cur in [
            expired.as_str(),
            alices.as_str(),
            evicted.as_str(),
            first.as_str(),
            "lfc1.AAAAAAAAAAAAAAAAAAAAAA",
            "garbage",
            "",
            l2.as_str(),
        ] {
            // Even with other arguments or a mismatched snapshot: nothing
            // tells a foreign cursor from an unknown one.
            for (d, snap) in [(&D1, None), (&D2, None), (&D1, Some("lfs1.x"))] {
                let e = t
                    .resume_cursor(&pid("bob"), cur, tool, d, snap)
                    .unwrap_err();
                assert_eq!(code(&e), want, "{cur:?}");
            }
        }
        // Bob's probes did not disturb alice's cursor or renew her lease.
        c.advance(Duration::from_secs(29 * 60));
        assert!(
            t.resume_cursor(&pid("alice"), &alices, tool, &D1, None)
                .is_ok()
        );
        c.advance(Duration::from_secs(31 * 60));
        assert!(
            t.resume_cursor(&pid("alice"), &alices, tool, &D1, None)
                .is_err()
        );
    }

    #[test]
    fn a_live_cursor_with_other_arguments_is_invalid_argument() {
        let c = Arc::new(ManualClock::fixed());
        let t = table(c);
        let lease = t.issue(&pid("bob"), "v1:g", 1);
        let other = t.issue(&pid("bob"), "v1:h", 2);
        let tool = "compare_revisions";
        let cur = t
            .put_cursor(&pid("bob"), &lease, tool, D1, "x".into())
            .unwrap();
        for (tl, d, snap) in [
            (tool, &D2, None),
            ("where_else", &D1, None),
            (tool, &D1, Some(other.as_str())),
            (tool, &D1, Some("garbage")),
        ] {
            let e = t.resume_cursor(&pid("bob"), &cur, tl, d, snap).unwrap_err();
            assert_eq!(e.code.as_str(), "invalid_argument", "{tl} {snap:?}");
        }
        // The cursor still works afterwards.
        assert!(t.resume_cursor(&pid("bob"), &cur, tool, &D1, None).is_ok());
    }

    #[test]
    fn snapshot_churn_releases_only_the_evicted_search_spill() {
        use crate::history::HistoryConfig;
        use crate::history::spill::{Pool, Refusal};

        let cfg = HistoryConfig::default();
        let reader = pid("reader");
        for cap in [2, 4, 8] {
            let clock = Arc::new(ManualClock::fixed());
            let table = LeaseTable::new(
                LeaseConfig {
                    per_principal_cap: cap,
                    ..Default::default()
                },
                clock.clone(),
            );
            let pool = Arc::new(Pool::default());
            let start_search = |generation: &str| {
                let lease = table.issue(&reader, generation, ());
                let chain =
                    HistoryChain::new(clock.now(), cfg.cursor_max_age_idle, cfg.cursor_max_age_abs);
                let spill = pool.new_search(&reader, &cfg).unwrap();
                let backing = Arc::downgrade(&spill);
                *chain.search.lock().unwrap() = Some(spill);
                let cursor = table
                    .put_page(
                        &reader,
                        &lease,
                        "search_code",
                        D1,
                        "page 2".into(),
                        Some(chain),
                    )
                    .unwrap();
                (cursor, backing)
            };
            let (older, old_spill) = start_search("old");
            let (newer, new_spill) = start_search("new");
            // Each distinct generation pins another snapshot for the same reader.
            for n in 2..cap {
                table.issue(&reader, &n.to_string(), ());
            }
            assert!(matches!(
                pool.new_search(&reader, &cfg),
                Err(Refusal::Principal)
            ));

            table.issue(&reader, "next", ());
            assert!(old_spill.upgrade().is_none());
            assert!(new_spill.upgrade().is_some());
            assert_eq!(
                table
                    .resume_page(&reader, &older, "search_code", &D1, None)
                    .unwrap_err()
                    .code
                    .as_str(),
                "snapshot_expired"
            );
            let (page, _) = table
                .resume_page(&reader, &newer, "search_code", &D1, None)
                .unwrap();
            assert_eq!(page.resume, "page 2");
            let _replacement = pool.new_search(&reader, &cfg).unwrap();
            assert!(matches!(
                pool.new_search(&reader, &cfg),
                Err(Refusal::Principal)
            ));
        }
    }

    /// S5 calibration of the 150-page T1 estimate at the lease layer.
    /// Setup and Git work are outside the reported duration.
    #[test]
    #[ignore = "manual history cursor capacity and timing measurement"]
    fn history_cursor_capacity_measurement() {
        use std::time::Instant;

        let cfg = crate::history::HistoryConfig::default();
        let caps = LeaseConfig::default();
        for other_readers in [0, 16, 64] {
            let clock = Arc::new(ManualClock::fixed());
            let t = LeaseTable::new(caps, clock.clone());
            for reader in 0..other_readers {
                let user = pid(&format!("reader-{reader}"));
                for n in 0..caps.per_principal_cap {
                    let lease = t.issue(&user, &n.to_string(), 0u32);
                    for page in 0..CURSORS_PER_LEASE {
                        t.put_cursor(&user, &lease, "list_tree", D1, page.to_string())
                            .unwrap();
                    }
                }
            }
            let user = pid("active");
            let lease = t.issue(&user, "v1:g", 1);
            // Two independently resumable searches on the same visible snapshot.
            let new_chain =
                || HistoryChain::new(clock.now(), cfg.cursor_max_age_idle, cfg.cursor_max_age_abs);
            let mut elapsed = Vec::new();
            for _ in 0..5 {
                let chains = [new_chain(), new_chain()];
                let mut cursors: [Option<String>; 2] = [None, None];
                let start = Instant::now();
                for page in 1..=150 {
                    for (i, chain) in chains.iter().enumerate() {
                        let digest = [i as u8; 32];
                        if let Some(token) = &cursors[i] {
                            let (r, h) = t
                                .resume_page(&user, token, "list_commits", &digest, Some(&lease))
                                .unwrap();
                            assert_eq!(r.resume, (page - 1).to_string());
                            assert!(Arc::ptr_eq(chain, &h.unwrap()));
                        }
                        cursors[i] = Some(
                            t.put_page(
                                &user,
                                &lease,
                                "list_commits",
                                digest,
                                page.to_string(),
                                Some(chain.clone()),
                            )
                            .unwrap(),
                        );
                    }
                }
                elapsed.push(start.elapsed().as_micros());
            }
            elapsed.sort_unstable();
            let other_cursors = other_readers * caps.per_principal_cap * CURSORS_PER_LEASE;
            eprintln!(
                "other_readers={other_readers} other_cursors={other_cursors} pages=300 median_us={}",
                elapsed[2]
            );
            // How far can another tab advance before an idle bookmark expires?
            let new_page = |chain: &Arc<HistoryChain>, n: usize| {
                t.put_page(
                    &user,
                    &lease,
                    "file_history",
                    D1,
                    n.to_string(),
                    Some(chain.clone()),
                )
                .unwrap()
            };
            let idle = new_page(&new_chain(), 0);
            let busy = new_chain();
            for n in 1..CURSORS_PER_LEASE {
                new_page(&busy, n);
            }
            assert!(t.lock().by_token[&lease].cursors.contains_key(&idle));
            new_page(&busy, CURSORS_PER_LEASE);
            assert_eq!(
                t.resume_page(&user, &idle, "file_history", &D1, None)
                    .unwrap_err()
                    .code
                    .as_str(),
                "snapshot_expired"
            );
        }
    }

    #[test]
    fn the_most_recently_used_cursors_survive() {
        let c = Arc::new(ManualClock::fixed());
        let t = table(c);
        let lease = t.issue(&pid("bob"), "v1:g", 1);
        let tool = "compare_revisions";
        let curs: Vec<String> = (0..CURSORS_PER_LEASE)
            .map(|i| {
                t.put_cursor(&pid("bob"), &lease, tool, D1, i.to_string())
                    .unwrap()
            })
            .collect();
        // Touch cursor 0 so cursor 1 is the LRU.
        t.resume_cursor(&pid("bob"), &curs[0], tool, &D1, None)
            .unwrap();
        t.put_cursor(&pid("bob"), &lease, tool, D1, "new".into())
            .unwrap();
        assert!(
            t.resume_cursor(&pid("bob"), &curs[0], tool, &D1, None)
                .is_ok()
        );
        assert!(
            t.resume_cursor(&pid("bob"), &curs[1], tool, &D1, None)
                .is_err()
        );
        for cur in &curs[2..] {
            assert!(t.resume_cursor(&pid("bob"), cur, tool, &D1, None).is_ok());
        }
    }
}
