//! The key set: JWK parsing, the cache, its refresh decisions and the
//! refresher thread (design `deploy.md` §2.4).
//!
//! The request path never does I/O: it reads the current [`KeySet`] and
//! the time of the last good fetch under a short lock. A fetch happens on
//! the `oidc-jwks` OS thread only. The decisions (when to refresh, when an
//! unknown `kid` may trigger an early refresh, when the set is too old to
//! trust) are a pure state machine over a [`Clock`], so the tests drive
//! them deterministically.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, SystemTime};

use lanternfish_scm::http::{Request, Transport, UreqTransport, origin_of};
use lanternfish_server::clock::Clock;
use serde_json::Value;

use super::Reason;
use super::jws::{Alg, PublicKey};
use super::{b64, json};

/// Most keys kept from one set.
pub const MAX_KEYS: usize = 64;
/// Largest JWKS or discovery body.
pub const MAX_BODY: u64 = 256 * 1024;
/// Fetch timeout.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
/// Lower clamp of the refresh interval **[T]**.
pub const MIN_REFRESH: Duration = Duration::from_secs(300);
/// First retry delay after a failed fetch **[T]**.
pub const RETRY_BASE: Duration = Duration::from_secs(5);

/// One usable key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub key: PublicKey,
    /// The JWK's own `alg`, when present (must equal the header's).
    pub alg: Option<Alg>,
}

/// An immutable, parsed key set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeySet {
    keys: HashMap<String, Key>,
}

impl KeySet {
    pub fn get(&self, kid: &str) -> Option<&Key> {
        self.keys.get(kid)
    }
    pub fn len(&self) -> usize {
        self.keys.len()
    }
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// Why a JWKS document was refused as a whole (operator log only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetError {
    /// Not a JSON object with a `keys` array (or duplicate members).
    Malformed,
    /// A key carries private members: the publisher is misconfigured.
    PrivateMember,
    /// No usable key after filtering.
    NoUsableKeys,
}

impl SetError {
    pub fn as_str(self) -> &'static str {
        match self {
            SetError::Malformed => "malformed",
            SetError::PrivateMember => "private_member",
            SetError::NoUsableKeys => "no_usable_keys",
        }
    }
}

const PRIVATE_MEMBERS: &[&str] = &["d", "p", "q", "dp", "dq", "qi", "oth", "k"];

fn b64_member(m: &serde_json::Map<String, Value>, k: &str) -> Option<Vec<u8>> {
    b64::decode(m.get(k)?.as_str()?.as_bytes())
}

/// One JWK → `(kid, key)`, or `None` when it is not usable here (it is
/// then ignored, not fatal).
fn parse_key(m: &serde_json::Map<String, Value>) -> Option<(String, Key)> {
    let kid = m.get("kid")?.as_str()?;
    if kid.is_empty() || kid.len() > super::jws::MAX_KID {
        return None;
    }
    match m.get("use") {
        None => {}
        Some(Value::String(u)) if u == "sig" => {}
        _ => return None,
    }
    if let Some(ops) = m.get("key_ops") {
        let a = ops.as_array()?;
        if !a.iter().any(|v| v.as_str() == Some("verify")) {
            return None;
        }
    }
    let alg = match m.get("alg") {
        None => None,
        Some(Value::String(s)) => Some(Alg::parse(s)?),
        Some(_) => return None,
    };
    let key = match m.get("kty")?.as_str()? {
        "RSA" => {
            let n = b64_member(m, "n")?;
            let e = b64_member(m, "e")?;
            // Canonical big-endian (no leading zero), 2048–8192 bits, e = 65537.
            if n.first().is_none_or(|&b| b == 0) || !(256..=1024).contains(&n.len()) {
                return None;
            }
            if e != [1, 0, 1] {
                return None;
            }
            PublicKey::Rsa { n, e }
        }
        "EC" => {
            if m.get("crv")?.as_str()? != "P-256" {
                return None;
            }
            let x = b64_member(m, "x")?;
            let y = b64_member(m, "y")?;
            if x.len() != 32 || y.len() != 32 {
                return None;
            }
            let mut point = Vec::with_capacity(65);
            point.push(4);
            point.extend(x);
            point.extend(y);
            PublicKey::P256 { point }
        }
        _ => return None,
    };
    if alg.is_some_and(|a| a != key.alg()) {
        return None;
    }
    Some((kid.to_string(), Key { key, alg }))
}

/// Parse a JWKS document under the design's rules.
pub fn parse_set(body: &[u8]) -> Result<KeySet, SetError> {
    let doc = json::object(body, MAX_BODY as usize).ok_or(SetError::Malformed)?;
    let keys = doc
        .get("keys")
        .and_then(|k| k.as_array())
        .ok_or(SetError::Malformed)?;
    let mut out: HashMap<String, Key> = HashMap::new();
    let mut dup: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for k in keys {
        let Some(m) = k.as_object() else {
            return Err(SetError::Malformed);
        };
        if PRIVATE_MEMBERS.iter().any(|p| m.contains_key(*p)) {
            return Err(SetError::PrivateMember);
        }
        // A kid seen twice (usable or not) is dropped with every key
        // carrying it: which one the IdP meant is unknowable.
        if let Some(kid) = m.get("kid").and_then(|v| v.as_str())
            && !seen.insert(kid.to_string())
        {
            dup.insert(kid.to_string());
        }
        if let Some((kid, key)) = parse_key(m) {
            out.insert(kid, key);
        }
    }
    out.retain(|kid, _| !dup.contains(kid));
    if out.len() > MAX_KEYS {
        // Keep a deterministic subset.
        let mut kids: Vec<String> = out.keys().cloned().collect();
        kids.sort();
        for k in kids.into_iter().skip(MAX_KEYS) {
            out.remove(&k);
        }
    }
    if out.is_empty() {
        return Err(SetError::NoUsableKeys);
    }
    Ok(KeySet { keys: out })
}

/// What a fetch returned.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub body: Vec<u8>,
    /// `Cache-Control: max-age`, seconds.
    pub max_age: Option<u64>,
}

/// The fetch seam: a real https client, or an in-memory fake in tests.
pub trait JwksFetch: Send + Sync + std::fmt::Debug {
    /// Fetch the key set document. The error is a short static reason.
    fn fetch(&self) -> Result<Fetched, &'static str>;
}

/// `max-age` of a `Cache-Control` value.
pub fn max_age(cc: &str) -> Option<u64> {
    cc.split(',').find_map(|d| {
        let d = d.trim();
        let v = d.strip_prefix("max-age=")?;
        v.trim_matches('"').parse().ok()
    })
}

/// Split an https URL into `(origin, path_and_query)`.
pub fn split_url(url: &str) -> Option<(String, String)> {
    if !url.starts_with("https://") || url.contains('#') {
        return None;
    }
    let origin = origin_of(url)?;
    // origin_of lowercases ASCII only, so lengths agree.
    let rest = &url[origin.len()..];
    let path = if rest.is_empty() { "/" } else { rest };
    if !path.starts_with('/') || path.starts_with("//") {
        return None;
    }
    Some((origin, path.to_string()))
}

/// What the UI's code flow keeps from the discovery document (design
/// `web-ui.md` §5.4): the fields as the provider wrote them. A member that
/// is not a string (or, for the methods, an array of strings) is absent;
/// the code flow checks the URLs itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Discovered {
    pub authorization_endpoint: Option<String>,
    pub token_endpoint: Option<String>,
    pub end_session_endpoint: Option<String>,
    /// `None`: the member is absent (RFC 8414 metadata, often omitted).
    pub code_challenge_methods_supported: Option<Vec<String>>,
}

/// The latest accepted discovery document, shared by the key set fetcher
/// (which writes it) and the UI's code flow (which reads it).
pub type DiscoveryCell = Arc<Mutex<Option<Discovered>>>;

impl Discovered {
    fn from_doc(doc: &serde_json::Map<String, Value>) -> Discovered {
        let s = |k: &str| doc.get(k).and_then(|v| v.as_str()).map(str::to_string);
        Discovered {
            authorization_endpoint: s("authorization_endpoint"),
            token_endpoint: s("token_endpoint"),
            end_session_endpoint: s("end_session_endpoint"),
            code_challenge_methods_supported: doc
                .get("code_challenge_methods_supported")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|m| m.as_str().map(str::to_string))
                        .collect()
                }),
        }
    }
}

/// Run a transport's future on this thread. `UreqTransport` completes on
/// first poll; anything still pending is an error, never a spin.
pub(crate) fn block_once(
    t: &dyn Transport,
    req: Request,
) -> Result<lanternfish_scm::http::Response, &'static str> {
    let mut fut = t.send(req);
    let mut cx = Context::from_waker(Waker::noop());
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(Ok(r)) => Ok(r),
        Poll::Ready(Err(_)) => Err("transport"),
        Poll::Pending => Err("transport_pending"),
    }
}

/// The https fetcher: discovery (unless `jwks_uri` is given), then the
/// key set; no redirects, the configured CA only, 10 s, 256 KiB.
#[derive(Debug)]
pub struct HttpFetch {
    issuer: String,
    jwks_uri: Option<String>,
    cross_origin: bool,
    ca_pem: Option<Vec<u8>>,
    resolved: Mutex<Option<(UreqTransport, String)>>,
    discovered: DiscoveryCell,
}

impl HttpFetch {
    pub fn new(
        issuer: String,
        jwks_uri: Option<String>,
        cross_origin: bool,
        ca_pem: Option<Vec<u8>>,
    ) -> Self {
        HttpFetch {
            issuer,
            jwks_uri,
            cross_origin,
            ca_pem,
            resolved: Mutex::new(None),
            discovered: DiscoveryCell::default(),
        }
    }

    /// The discovery document's code-flow fields, updated on every
    /// successful discovery (never when `jwks_uri` is explicit).
    pub fn discovery(&self) -> DiscoveryCell {
        self.discovered.clone()
    }

    fn transport(&self, origin: &str) -> Result<UreqTransport, &'static str> {
        match &self.ca_pem {
            Some(pem) => UreqTransport::with_ca(origin, FETCH_TIMEOUT, MAX_BODY, pem),
            None => UreqTransport::new(origin, FETCH_TIMEOUT, MAX_BODY),
        }
        .map_err(|_| "transport_config")
    }

    fn get(t: &UreqTransport, path: &str) -> Result<lanternfish_scm::http::Response, &'static str> {
        let mut req = Request::get(path);
        req.headers.push((
            "accept".into(),
            lanternfish_scm::http::HeaderValue::plain("application/json"),
        ));
        let r = block_once(t, req)?;
        if r.status != 200 {
            return Err("status");
        }
        Ok(r)
    }

    /// The jwks_uri to use: explicit, or from discovery.
    fn resolve(&self) -> Result<String, &'static str> {
        let (iss_origin, _) = split_url(&self.issuer).ok_or("issuer_url")?;
        let uri = match &self.jwks_uri {
            Some(u) => u.clone(),
            None => {
                let disc = format!(
                    "{}/.well-known/openid-configuration",
                    self.issuer.trim_end_matches('/')
                );
                let (o, p) = split_url(&disc).ok_or("issuer_url")?;
                let t = self.transport(&o)?;
                let r = Self::get(&t, &p)?;
                let doc = json::object(&r.body, MAX_BODY as usize).ok_or("discovery_malformed")?;
                // The document's issuer must be ours, exactly.
                if doc.get("issuer").and_then(|v| v.as_str()) != Some(self.issuer.as_str()) {
                    return Err("discovery_issuer_mismatch");
                }
                *self.discovered.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(Discovered::from_doc(&doc));
                doc.get("jwks_uri")
                    .and_then(|v| v.as_str())
                    .ok_or("discovery_malformed")?
                    .to_string()
            }
        };
        let (jo, _) = split_url(&uri).ok_or("jwks_uri_not_https")?;
        if jo != iss_origin && !self.cross_origin {
            return Err("jwks_uri_cross_origin");
        }
        Ok(uri)
    }
}

impl JwksFetch for HttpFetch {
    fn fetch(&self) -> Result<Fetched, &'static str> {
        let mut slot = self.resolved.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            let uri = self.resolve()?;
            let (o, p) = split_url(&uri).ok_or("jwks_uri_not_https")?;
            *slot = Some((self.transport(&o)?, p));
        }
        let Some((t, p)) = slot.as_ref() else {
            return Err("unresolved");
        };
        match Self::get(t, p) {
            Ok(r) => Ok(Fetched {
                max_age: r.header("cache-control").and_then(max_age),
                body: r.body,
            }),
            Err(e) => {
                // Re-run discovery next time (the IdP may have moved its keys).
                *slot = None;
                Err(e)
            }
        }
    }
}

/// Cache settings.
#[derive(Debug, Clone, Copy)]
pub struct CacheConfig {
    pub refresh_max: Duration,
    pub min_refresh_interval: Duration,
    pub max_stale: Duration,
}

/// The state of the key set, for readiness and metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JwksState {
    NeverFetched,
    Ok,
    Stale,
}

impl JwksState {
    pub fn as_str(self) -> &'static str {
        match self {
            JwksState::NeverFetched => "never_fetched",
            JwksState::Ok => "ok",
            JwksState::Stale => "stale",
        }
    }
}

#[derive(Debug)]
struct State {
    set: Option<Arc<KeySet>>,
    fetched_at: Option<SystemTime>,
    next: SystemTime,
    last_early: Option<SystemTime>,
    early_requested: bool,
    /// A fetch is running on the refresher thread.
    in_flight: bool,
    failures: u32,
}

/// Counters for `/metrics`.
#[derive(Debug, Default)]
pub struct CacheCounters {
    pub refresh_ok: AtomicU64,
    pub refresh_failed: AtomicU64,
    pub early_refreshes: AtomicU64,
}

/// The key-set cache shared by the authenticator and the refresher.
#[derive(Debug)]
pub struct JwksCache {
    cfg: CacheConfig,
    clock: Arc<dyn Clock>,
    fetch: Arc<dyn JwksFetch>,
    st: Mutex<State>,
    cv: Condvar,
    stop: AtomicBool,
    /// Bumped when a fetch ends (applied or failed): what a request that
    /// met an unknown `kid` waits on, bounded (see [`JwksCache::epoch`]).
    done: tokio::sync::watch::Sender<u64>,
    pub counters: CacheCounters,
}

fn since(now: SystemTime, then: SystemTime) -> Duration {
    now.duration_since(then).unwrap_or(Duration::ZERO)
}

impl JwksCache {
    pub fn new(cfg: CacheConfig, clock: Arc<dyn Clock>, fetch: Arc<dyn JwksFetch>) -> Self {
        let now = clock.now();
        JwksCache {
            cfg,
            clock,
            fetch,
            st: Mutex::new(State {
                set: None,
                fetched_at: None,
                next: now,
                last_early: None,
                early_requested: false,
                in_flight: false,
                failures: 0,
            }),
            cv: Condvar::new(),
            stop: AtomicBool::new(false),
            done: tokio::sync::watch::Sender::new(0),
            counters: CacheCounters::default(),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The key set if it may be used now (fail closed otherwise).
    pub fn usable(&self) -> Result<Arc<KeySet>, Reason> {
        let now = self.clock.now();
        let st = self.lock();
        let (Some(set), Some(at)) = (&st.set, st.fetched_at) else {
            return Err(Reason::JwksNeverFetched);
        };
        if since(now, at) > self.cfg.max_stale {
            return Err(Reason::JwksStale);
        }
        Ok(set.clone())
    }

    /// `(state, age of the last good fetch, keys)`.
    pub fn status(&self) -> (JwksState, Option<Duration>, usize) {
        let now = self.clock.now();
        let st = self.lock();
        match (&st.set, st.fetched_at) {
            (Some(s), Some(at)) => {
                let age = since(now, at);
                let state = if age > self.cfg.max_stale {
                    JwksState::Stale
                } else {
                    JwksState::Ok
                };
                (state, Some(age), s.len())
            }
            _ => (JwksState::NeverFetched, None, 0),
        }
    }

    /// An unknown `kid` was seen: ask for an early refresh, at most once
    /// per `min_refresh_interval` (coalesced). Never blocks. Returns
    /// whether this call scheduled one.
    pub fn unknown_kid(&self) -> bool {
        let now = self.clock.now();
        let mut st = self.lock();
        if st
            .last_early
            .is_some_and(|t| since(now, t) < self.cfg.min_refresh_interval)
        {
            return false;
        }
        st.last_early = Some(now);
        st.early_requested = true;
        self.counters
            .early_refreshes
            .fetch_add(1, Ordering::Relaxed);
        drop(st);
        self.cv.notify_all();
        true
    }

    /// The number of fetches ended so far, and a receiver that sees the
    /// next one end. A request refused for an unknown `kid` reads it
    /// *before* authenticating and may then wait, bounded, for a later
    /// value (oidc-second-idp L1). Waiting holds no thread.
    pub fn epoch(&self) -> tokio::sync::watch::Receiver<u64> {
        self.done.subscribe()
    }

    /// An early refresh is requested or a fetch is running: a caller that
    /// met an unknown `kid` has something to wait for. Never blocks.
    pub fn refetch_pending(&self) -> bool {
        let st = self.lock();
        st.early_requested || st.in_flight
    }

    /// Whether the current set holds `kid` (whatever its freshness).
    pub fn has_kid(&self, kid: &str) -> bool {
        self.lock()
            .set
            .as_ref()
            .is_some_and(|s| s.get(kid).is_some())
    }

    /// A refresh is due now.
    pub fn due(&self) -> bool {
        let now = self.clock.now();
        let st = self.lock();
        st.early_requested || now >= st.next
    }

    /// Fetch once and apply the result (the refresher's step; tests call
    /// it directly). Returns the outcome for the operator log.
    pub fn refresh_once(&self) -> Result<usize, &'static str> {
        {
            let mut st = self.lock();
            st.early_requested = false;
            st.in_flight = true;
        }
        let r = self.fetch.fetch().and_then(|f| {
            parse_set(&f.body)
                .map(|s| (s, f.max_age))
                .map_err(SetError::as_str)
        });
        let now = self.clock.now();
        let mut st = self.lock();
        st.in_flight = false;
        // The epoch is bumped before the lock is released (below), so
        // whoever sees the new set under the lock (`has_kid`) also sees the
        // new epoch: no window where a key is present but the epoch is not
        // yet moved (which would refuse a request whose key just arrived).
        let out = match r {
            Ok((set, max_age)) => {
                let n = set.len();
                // Replace, never merge: a key the IdP removed is gone now.
                st.set = Some(Arc::new(set));
                st.fetched_at = Some(now);
                st.failures = 0;
                let iv = Duration::from_secs(max_age.unwrap_or(u64::MAX))
                    .clamp(MIN_REFRESH, self.cfg.refresh_max.max(MIN_REFRESH));
                st.next = now + iv;
                self.counters.refresh_ok.fetch_add(1, Ordering::Relaxed);
                Ok(n)
            }
            Err(why) => {
                st.failures = st.failures.saturating_add(1);
                let back = RETRY_BASE
                    .saturating_mul(1u32 << st.failures.saturating_sub(1).min(16))
                    .min(self.cfg.refresh_max.max(RETRY_BASE));
                st.next = now + back;
                self.counters.refresh_failed.fetch_add(1, Ordering::Relaxed);
                Err(why)
            }
        };
        // Under the lock: `send_modify` only stores and notifies; waiters
        // run on their own tasks and take the lock after it is released.
        self.done.send_modify(|n| *n = n.wrapping_add(1));
        drop(st);
        out
    }

    /// When the next scheduled refresh is due.
    fn wait_until(&self) -> Duration {
        let now = self.clock.now();
        let st = self.lock();
        if st.early_requested {
            Duration::ZERO
        } else {
            st.next.duration_since(now).unwrap_or(Duration::ZERO)
        }
    }

    /// Ask the refresher thread to end.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.cv.notify_all();
    }

    /// The refresher loop (run on its own OS thread). `on` receives each
    /// outcome for logging.
    pub fn run(&self, on: &dyn Fn(Result<usize, &'static str>)) {
        while !self.stop.load(Ordering::SeqCst) {
            let wait = self.wait_until();
            if !wait.is_zero() {
                let st = self.lock();
                // An early refresh requested since `wait_until` ran: its
                // notify may already have passed (no lost wake-up).
                if st.early_requested {
                    continue;
                }
                // Wake at most every second to notice a stop; an early
                // refresh request notifies the condvar.
                let _ = self
                    .cv
                    .wait_timeout(st, wait.min(Duration::from_secs(1)))
                    .unwrap_or_else(|e| e.into_inner());
                continue;
            }
            on(self.refresh_once());
        }
    }
}

/// Spawn the `oidc-jwks` thread.
pub fn spawn(
    cache: Arc<JwksCache>,
    on: Box<dyn Fn(Result<usize, &'static str>) + Send>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("oidc-jwks".into())
        .spawn(move || cache.run(on.as_ref()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ec_jwk(kid: &str) -> Value {
        json!({"kty":"EC","crv":"P-256","kid":kid,
               "x":"f83OJ3D2xF1Bg8vub9tLe1gHMzV76e8Tus9uPHvRVEU",
               "y":"x_FEzRu9m36HLN_tue659LNpXW6pCyStikYjKIWI5a0"})
    }

    fn set(keys: Vec<Value>) -> Vec<u8> {
        serde_json::to_vec(&json!({ "keys": keys })).unwrap()
    }

    #[test]
    fn parses_and_filters_keys() {
        let mut enc = ec_jwk("e");
        enc["use"] = json!("enc");
        let mut ops = ec_jwk("o");
        ops["key_ops"] = json!(["sign"]);
        let mut wrong_alg = ec_jwk("w");
        wrong_alg["alg"] = json!("RS256");
        let mut p384 = ec_jwk("c");
        p384["crv"] = json!("P-384");
        let hmac = json!({"kty":"oct","kid":"h","alg":"HS256"});
        let s = parse_set(&set(vec![ec_jwk("a"), enc, ops, wrong_alg, p384, hmac])).unwrap();
        assert_eq!(s.len(), 1);
        assert!(s.get("a").is_some());
    }

    #[test]
    fn refuses_weak_rsa_and_private_members_and_duplicate_kids() {
        let weak: Value = serde_json::from_slice(include_bytes!(
            "../../tests/fixtures/oidc/rsa-1024.jwk.json"
        ))
        .unwrap();
        assert_eq!(
            parse_set(&set(vec![weak])).unwrap_err(),
            SetError::NoUsableKeys
        );
        let mut private = ec_jwk("p");
        private["d"] = json!("jpsQnnGQmL-YBIffH1136cspYG6-0iY7X1fCE9-E9LI");
        assert_eq!(
            parse_set(&set(vec![ec_jwk("a"), private])).unwrap_err(),
            SetError::PrivateMember
        );
        let s = parse_set(&set(vec![ec_jwk("a"), ec_jwk("b"), ec_jwk("b")])).unwrap();
        assert!(s.get("b").is_none() && s.get("a").is_some());
        assert_eq!(
            parse_set(br#"{"keys":[],"keys":[]}"#).unwrap_err(),
            SetError::Malformed
        );
        assert_eq!(parse_set(b"[]").unwrap_err(), SetError::Malformed);
    }

    #[test]
    fn urls_and_cache_control() {
        assert_eq!(
            split_url("https://IdP.example.test:8443/realms/r/certs?x=1"),
            Some((
                "https://idp.example.test:8443".into(),
                "/realms/r/certs?x=1".into()
            ))
        );
        assert_eq!(
            split_url("https://idp.example.test"),
            Some(("https://idp.example.test".into(), "/".into()))
        );
        for bad in [
            "http://idp.example.test/x",
            "https://u@idp.example.test/x",
            "https://idp.example.test//x",
            "https://idp.example.test/x#f",
        ] {
            assert_eq!(split_url(bad), None, "{bad}");
        }
        assert_eq!(max_age("public, max-age=600"), Some(600));
        assert_eq!(max_age("no-cache"), None);
    }
}
