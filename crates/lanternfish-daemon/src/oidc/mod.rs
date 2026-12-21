//! OIDC bearer authentication (design `deploy.md` §2, amending `e2e.md`
//! §5.3): access tokens signed by the configured issuer become principals.
//!
//! - [`jws`]: compact JWS parsing and RS256/ES256 verification on `ring`;
//! - [`claims`]: `iss`, `aud`, time bounds, required claims, the principal;
//! - [`jwks`]: the key set, its cache and the refresher thread;
//! - [`links`]: IdP link claims (asserted per request, written off the
//!   request path);
//! - [`login`]: the browser UI's authorization-code flow (design
//!   `web-ui.md` §5.4), over the same discovery, transport and
//!   authenticator.
//!
//! Every failure is the server's one [`AuthError::Unauthorized`]. The
//! reason goes to a counter and a sampled operator log event, and is an
//! enum: no token byte, claim value (other than the principal id) or key
//! ever reaches a log.

pub mod b64;
pub mod claims;
pub mod json;
pub mod jwks;
pub mod jws;
pub mod links;
pub mod login;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};
use lanternfish_server::clock::Clock;
use lanternfish_server::principal::{
    AuthError, Authenticator, Principal, PrincipalId, PrincipalKind,
};
use serde_json::{Map, Value};

use crate::config::{Config, OidcConfig, PrincipalKindConfig, RequiredClaimConfig};
use crate::log;

/// Why a token was refused (operator-facing only; never in a response).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Reason {
    Malformed,
    Header,
    UnknownKid,
    KeyMismatch,
    Signature,
    Claims,
    Expired,
    NotYetValid,
    Principal,
    JwksNeverFetched,
    JwksStale,
    /// The principal claim's value looks like a reusable login (D39).
    ReusableLogin,
}

/// Number of [`Reason`]s.
pub const REASONS: usize = 12;

impl Reason {
    pub const ALL: [Reason; REASONS] = [
        Reason::Malformed,
        Reason::Header,
        Reason::UnknownKid,
        Reason::KeyMismatch,
        Reason::Signature,
        Reason::Claims,
        Reason::Expired,
        Reason::NotYetValid,
        Reason::Principal,
        Reason::JwksNeverFetched,
        Reason::JwksStale,
        Reason::ReusableLogin,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Reason::Malformed => "malformed",
            Reason::Header => "header",
            Reason::UnknownKid => "unknown_kid",
            Reason::KeyMismatch => "key_mismatch",
            Reason::Signature => "signature",
            Reason::Claims => "claims",
            Reason::Expired => "expired",
            Reason::NotYetValid => "not_yet_valid",
            Reason::Principal => "principal",
            Reason::JwksNeverFetched => "jwks_never_fetched",
            Reason::JwksStale => "jwks_stale",
            Reason::ReusableLogin => "reusable_login",
        }
    }

    fn index(self) -> usize {
        Reason::ALL.iter().position(|r| *r == self).unwrap_or(0)
    }
}

/// The verification settings, resolved from the config.
#[derive(Debug, Clone)]
pub struct Settings {
    pub algorithms: Vec<jws::Alg>,
    pub require_at_jwt: bool,
    pub rules: claims::Rules,
    pub display_claim: Option<String>,
    /// Configured `[[principal]]`s with `kind = "service"`.
    pub services: BTreeSet<String>,
}

/// The configured algorithms.
pub fn algorithms(o: &OidcConfig) -> Vec<jws::Alg> {
    o.algorithms
        .iter()
        .filter_map(|a| jws::Alg::parse(a))
        .collect()
}

/// The RFC 9728 metadata of `auth.oidc.resource`, naming `issuer` as
/// the one authorization server (`None`: the key is absent, so no
/// document is served and the 401 challenge stays plain `Bearer`).
// `auth.oidc.resource` stays optional (D54); `Config::warnings` warns when
// it is absent in OIDC mode and when it disagrees with `audience` or with
// the host of `serve.ui.public_url`. Only the form is refused here.
pub fn resource_metadata(
    o: &OidcConfig,
) -> Result<Option<lanternfish_server::resource_meta::ResourceMetadata>> {
    o.resource
        .as_deref()
        .map(|r| {
            lanternfish_server::resource_meta::ResourceMetadata::new(r, &o.issuer)
                .map_err(anyhow::Error::msg)
                .context("auth.oidc.resource")
        })
        .transpose()
}

/// The claim rules of `[auth.oidc]`.
pub fn rules(o: &OidcConfig) -> claims::Rules {
    claims::Rules {
        issuer: o.issuer.clone(),
        audience: o.audience.clone(),
        azp_allowlist: o.azp_allowlist.clone(),
        leeway_s: o.leeway_s as i64,
        max_token_age_s: o.max_token_age_s.map(|x| x as i64),
        require_iat: !o.link_claims.is_empty(),
        require: o
            .require_claims
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    match v {
                        RequiredClaimConfig::Equals(s) => claims::Required::Equals(s.clone()),
                        RequiredClaimConfig::Contains(c) => {
                            claims::Required::Contains(c.contains.clone())
                        }
                    },
                )
            })
            .collect(),
        principal_claim: o.principal_claim.clone(),
        principal_prefix: o.principal_prefix.clone(),
        principal_claim_is_stable: o.principal_claim_is_stable.is_some(),
    }
}

impl Settings {
    pub fn from_config(cfg: &Config, o: &OidcConfig) -> Self {
        Settings {
            algorithms: algorithms(o),
            require_at_jwt: o.require_at_jwt,
            rules: rules(o),
            display_claim: o.display_claim.clone(),
            services: cfg
                .principals
                .iter()
                .filter(|p| p.kind == PrincipalKindConfig::Service)
                .map(|p| p.id.clone())
                .collect(),
        }
    }
}

/// Design §2.3 steps 1 to 4: shape, header, key and signature; the payload
/// as an object. Shared by the bearer path and the UI's ID-token check
/// (D39), which pass their own header rule.
pub fn signed_payload(
    token: &str,
    algorithms: &[jws::Alg],
    require_at_jwt: bool,
    cache: &jwks::JwksCache,
) -> Result<Map<String, Value>, Reason> {
    let parsed = jws::parse(token, algorithms, require_at_jwt)?;
    let set = cache.usable()?;
    let Some(key) = set.get(&parsed.header.kid) else {
        return Err(Reason::UnknownKid);
    };
    if key.key.alg() != parsed.header.alg || key.alg.is_some_and(|a| a != parsed.header.alg) {
        return Err(Reason::KeyMismatch);
    }
    jws::verify(
        parsed.header.alg,
        &key.key,
        parsed.signing_input,
        &parsed.signature,
    )?;
    json::object(&parsed.payload, jws::MAX_PAYLOAD).ok_or(Reason::Claims)
}

/// Counters for `/metrics` (`lf_auth_failures_total{mode="oidc",reason}`).
#[derive(Debug, Default)]
pub struct AuthCounters {
    failures: [AtomicU64; REASONS],
    pub accepted: AtomicU64,
    /// `lf_oidc_reusable_login_total{cause}` (D39).
    reusable: [AtomicU64; 7],
    /// `oidc_principal_looks_like_login` events written (one per cause per
    /// [`REUSABLE_LOGIN_LOG_INTERVAL`] at most).
    pub reusable_logged: AtomicU64,
}

impl AuthCounters {
    pub fn failures(&self) -> Vec<(Reason, u64)> {
        Reason::ALL
            .iter()
            .map(|r| (*r, self.failures[r.index()].load(Ordering::Relaxed)))
            .collect()
    }

    /// `(cause, count)` of tokens refused as reusable logins (D39).
    pub fn reusable_logins(&self) -> Vec<(claims::LoginCause, u64)> {
        claims::LoginCause::ALL
            .iter()
            .map(|c| (*c, self.reusable[c.index()].load(Ordering::Relaxed)))
            .collect()
    }
}

/// At most one `oidc_principal_looks_like_login` event per cause per this
/// interval (D39): a flood of such tokens (each one signed by the provider:
/// the rule runs after every other check) cannot flood the log.
pub const REUSABLE_LOGIN_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// At most one event per slot per interval, on a clock passed in.
#[derive(Debug)]
pub struct Sampler<const N: usize> {
    interval: Duration,
    last: [Option<Instant>; N],
}

impl<const N: usize> Sampler<N> {
    pub fn new(interval: Duration) -> Self {
        Sampler {
            interval,
            last: [None; N],
        }
    }

    /// Should slot `i` log at `now`? Records it when it should.
    pub fn allow(&mut self, i: usize, now: Instant) -> bool {
        let Some(slot) = self.last.get_mut(i) else {
            return false;
        };
        if slot.is_some_and(|t| now.saturating_duration_since(t) < self.interval) {
            return false;
        }
        *slot = Some(now);
        true
    }
}

/// Identifier claims whose presence the reusable-login event names (names
/// only, never values), so the operator sees which immutable claim the
/// provider offers.
pub const ID_CLAIM_HINTS: [&str; 3] = ["uid", "oid", "sub"];

/// What a verified token tells the link layer.
#[derive(Debug)]
pub struct Verified<'a> {
    pub principal: &'a PrincipalId,
    pub payload: &'a Map<String, Value>,
    /// `iat` (seconds): orders tokens of one principal. Required whenever
    /// link claims are configured; a token without it is never observed.
    pub issued: f64,
    pub exp: f64,
    pub now: f64,
}

/// Observes every accepted token (the IdP link layer).
pub trait LinkObserver: Send + Sync + std::fmt::Debug {
    fn observe(&self, v: &Verified<'_>);
}

/// The OIDC [`Authenticator`].
pub struct OidcAuthenticator {
    settings: Settings,
    cache: Arc<jwks::JwksCache>,
    clock: Arc<dyn Clock>,
    links: Option<Arc<dyn LinkObserver>>,
    pub counters: Arc<AuthCounters>,
    last_log: Mutex<Sampler<REASONS>>,
    login_log: Mutex<Sampler<7>>,
}

impl std::fmt::Debug for OidcAuthenticator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Issuer and audience are configuration, not secrets; keys and
        // tokens are never printed.
        f.debug_struct("OidcAuthenticator")
            .field("issuer", &self.settings.rules.issuer)
            .field("audience", &self.settings.rules.audience)
            .finish_non_exhaustive()
    }
}

fn unix_s(t: SystemTime) -> f64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

impl OidcAuthenticator {
    pub fn new(
        settings: Settings,
        cache: Arc<jwks::JwksCache>,
        clock: Arc<dyn Clock>,
        links: Option<Arc<dyn LinkObserver>>,
    ) -> Self {
        OidcAuthenticator {
            settings,
            cache,
            clock,
            links,
            counters: Arc::new(AuthCounters::default()),
            last_log: Mutex::new(Sampler::new(Duration::from_secs(1))),
            login_log: Mutex::new(Sampler::new(REUSABLE_LOGIN_LOG_INTERVAL)),
        }
    }

    pub fn cache(&self) -> &Arc<jwks::JwksCache> {
        &self.cache
    }

    /// Every check of design §2.3, in order.
    pub fn verify(&self, token: &str) -> Result<Principal, Reason> {
        let s = &self.settings;
        let payload = match signed_payload(token, &s.algorithms, s.require_at_jwt, &self.cache) {
            Ok(p) => p,
            Err(Reason::UnknownKid) => {
                // Wake the refresher (rate-limited); never wait here.
                self.cache.unknown_kid();
                return Err(Reason::UnknownKid);
            }
            Err(r) => return Err(r),
        };
        let now = unix_s(self.clock.now());
        let c = match claims::check(&payload, &s.rules, now) {
            Ok(c) => c,
            Err(Reason::ReusableLogin) => {
                if let Some(cause) = claims::login_cause(&payload, &s.rules) {
                    self.reusable_login(cause, &payload);
                }
                return Err(Reason::ReusableLogin);
            }
            Err(r) => return Err(r),
        };
        let id = PrincipalId::new(c.principal_id.clone());
        // A token without `iat` reaches here only without link claims
        // (`require_iat`), where there is nothing to order or observe.
        if let (Some(l), Some(iat)) = (&self.links, c.iat) {
            l.observe(&Verified {
                principal: &id,
                payload: &payload,
                issued: iat,
                exp: c.exp + s.rules.leeway_s as f64,
                now,
            });
        }
        let display = s
            .display_claim
            .as_ref()
            .and_then(|k| payload.get(k))
            .and_then(|v| v.as_str())
            .filter(|d| d.len() <= 256 && !d.chars().any(char::is_control))
            .map_or_else(|| c.principal_id.clone(), str::to_string);
        let kind = if s.services.contains(&c.principal_id) {
            PrincipalKind::Service
        } else {
            PrincipalKind::User
        };
        // The token's own expiry, from the verified `exp` (seconds), as
        // the claim says: the leeway is the server's tolerance, not the
        // token's life.
        let token_expires_at = Some((c.exp * 1000.0) as i64);
        Ok(Principal {
            id,
            display,
            kind,
            restriction: None,
            token_expires_at,
        })
    }

    /// D39: count the cause, and tell the operator (sampled per cause) what
    /// was refused and how to fix it. The claim's value is never logged:
    /// it is a login (often an e-mail address) of someone who was refused,
    /// and the operator needs only the claim, the cause and which immutable
    /// claims the provider sends to act.
    fn reusable_login(&self, cause: claims::LoginCause, payload: &Map<String, Value>) {
        self.counters.reusable[cause.index()].fetch_add(1, Ordering::Relaxed);
        let ok = self
            .login_log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allow(cause.index(), Instant::now());
        if !ok {
            return;
        }
        self.counters
            .reusable_logged
            .fetch_add(1, Ordering::Relaxed);
        let claim = &self.settings.rules.principal_claim;
        let present: Vec<Value> = ID_CLAIM_HINTS
            .iter()
            .filter(|c| *c != claim && payload.get(**c).is_some_and(Value::is_string))
            .map(|c| Value::from(*c))
            .collect();
        let fix = match cause {
            claims::LoginCause::OktaSub => {
                "this is an Okta access token, whose sub is the user's login: set \
                 auth.oidc.principal_claim = \"uid\" (the immutable Okta user id) and rename \
                 [[principal]] ids to oidc:<uid>"
            }
            _ => {
                "set auth.oidc.principal_claim to the provider's immutable user id claim \
                 (operator guide §4.3) and rename [[principal]] ids; only if this claim's values \
                 are never renamed or reused, set auth.oidc.principal_claim_is_stable to its name"
            }
        };
        log::event(
            crate::config::LogLevel::Warn,
            "serve",
            "oidc_principal_looks_like_login",
            &[
                ("principal_claim", Value::from(claim.as_str())),
                ("cause", Value::from(cause.as_str())),
                ("id_claims_present", Value::Array(present)),
                ("fix", Value::from(fix)),
            ],
        );
    }

    fn refused(&self, r: Reason) {
        self.counters.failures[r.index()].fetch_add(1, Ordering::Relaxed);
        // Sampled: at most one event per reason per second.
        let ok = self
            .last_log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allow(r.index(), Instant::now());
        if !ok {
            return;
        }
        log::event(
            crate::config::LogLevel::Info,
            "serve",
            "auth_refused",
            &[
                ("mode", Value::from("oidc")),
                ("reason", Value::from(r.as_str())),
            ],
        );
    }
}

impl Authenticator for OidcAuthenticator {
    fn authenticate(&self, bearer: &str) -> Result<Principal, AuthError> {
        match self.verify(bearer) {
            Ok(p) => {
                self.counters.accepted.fetch_add(1, Ordering::Relaxed);
                Ok(p)
            }
            Err(r) => {
                self.refused(r);
                Err(AuthError::Unauthorized)
            }
        }
    }

    fn authenticate_again(&self, bearer: &str) -> Result<Principal, AuthError> {
        // The first refusal (`unknown_kid`) was counted and logged; a
        // second one is not, so each request counts at most one failure.
        match self.verify(bearer) {
            Ok(p) => {
                self.counters.accepted.fetch_add(1, Ordering::Relaxed);
                Ok(p)
            }
            Err(_) => Err(AuthError::Unauthorized),
        }
    }

    fn key_epoch(&self) -> Option<tokio::sync::watch::Receiver<u64>> {
        Some(self.cache.epoch())
    }

    fn key_refetch_may_help(&self, bearer: &str, epoch: u64) -> bool {
        // Only a well-formed token whose header names a key: anything else
        // was refused for a reason no refetch changes.
        let Ok(parsed) = jws::parse(
            bearer,
            &self.settings.algorithms,
            self.settings.require_at_jwt,
        ) else {
            return false;
        };
        if self.cache.has_kid(&parsed.header.kid) {
            // A fetch that ended since `epoch` brought the key in.
            *self.cache.epoch().borrow() != epoch
        } else {
            // The refusal requested the early refresh (rate-limited for the
            // whole process); worth waiting only while one is pending.
            self.cache.refetch_pending()
        }
    }
}

/// The running OIDC layer of a daemon: authenticator, key cache and its
/// refresher, and the IdP link layer.
#[derive(Debug)]
pub struct Oidc {
    pub auth: Arc<OidcAuthenticator>,
    pub cache: Arc<jwks::JwksCache>,
    pub asserted: Arc<links::AssertedLinks>,
    pub link_counters: Arc<links::LinkCounters>,
    /// The UI's code flow, when `[serve.ui.oidc]` is configured.
    pub code_flow: Option<Arc<login::CodeFlow>>,
    writer: Option<links::WriterHandle>,
    refresher: Option<std::thread::JoinHandle<()>>,
}

impl Oidc {
    /// Build and start the layer from a validated config: the refresher
    /// thread starts at once (the first fetch may fail; every token is
    /// then refused and the daemon is not ready, but it does not exit).
    pub fn start(cfg: &Config, clock: Arc<dyn Clock>) -> Result<Oidc> {
        let o = cfg.auth.oidc.as_ref().context("auth.oidc")?;
        let ca = match &o.ca_file {
            Some(p) => Some(crate::config::read_public_file("auth.oidc.ca_file", p)?),
            None => None,
        };
        let fetch = Arc::new(jwks::HttpFetch::new(
            o.issuer.clone(),
            o.jwks_uri.clone(),
            o.jwks_cross_origin,
            ca,
        ));
        let discovery = o.jwks_uri.is_none().then(|| fetch.discovery());
        Self::start_with_discovery(cfg, clock, fetch, true, discovery)
    }

    /// [`Oidc::start`] with any fetcher; `writer` starts the link writer
    /// (on the store at `cfg.store_path()`).
    pub fn start_with(
        cfg: &Config,
        clock: Arc<dyn Clock>,
        fetch: Arc<dyn jwks::JwksFetch>,
        writer: bool,
    ) -> Result<Oidc> {
        Self::start_with_discovery(cfg, clock, fetch, writer, None)
    }

    /// [`Oidc::start_with`], and the UI's code flow (when configured)
    /// reading endpoints from `discovery`.
    pub fn start_with_discovery(
        cfg: &Config,
        clock: Arc<dyn Clock>,
        fetch: Arc<dyn jwks::JwksFetch>,
        writer: bool,
        discovery: Option<jwks::DiscoveryCell>,
    ) -> Result<Oidc> {
        let o = cfg.auth.oidc.as_ref().context("auth.oidc")?;
        let cache = Arc::new(jwks::JwksCache::new(
            jwks::CacheConfig {
                refresh_max: Duration::from_secs(o.jwks_refresh_max_s),
                min_refresh_interval: Duration::from_secs(o.jwks_min_refresh_interval_s),
                max_stale: Duration::from_secs(o.jwks_max_stale_s),
            },
            clock.clone(),
            fetch,
        ));
        let code_flow = match cfg.ui_oidc() {
            Some(u) => Some(Arc::new(login::CodeFlow::new(
                u,
                o,
                discovery,
                cache.clone(),
                clock.clone(),
            )?)),
            None => None,
        };
        let link_counters = Arc::new(links::LinkCounters::default());
        let asserted = Arc::new(links::AssertedLinks::from_config(cfg, o)?);
        let writer = if writer && !o.link_claims.is_empty() {
            Some(links::WriterHandle::start(
                cfg.store_path(),
                Duration::from_secs(o.idp_link_ttl_s),
                link_counters.clone(),
            )?)
        } else {
            None
        };
        let observer: Arc<dyn LinkObserver> = Arc::new(links::Observer {
            asserted: asserted.clone(),
            writer: writer.as_ref().map(|w| w.sender()),
        });
        let auth = Arc::new(OidcAuthenticator::new(
            Settings::from_config(cfg, o),
            cache.clone(),
            clock,
            Some(observer),
        ));
        let c = cache.clone();
        let refresher = jwks::spawn(
            c,
            Box::new(|r| match r {
                Ok(n) => log::event(
                    crate::config::LogLevel::Info,
                    "serve",
                    "oidc_jwks_refreshed",
                    &[("keys", Value::from(n))],
                ),
                Err(why) => log::event(
                    crate::config::LogLevel::Warn,
                    "serve",
                    "oidc_jwks_refresh_failed",
                    &[("reason", Value::from(why))],
                ),
            }),
        )
        .context("spawning the oidc-jwks thread")?;
        Ok(Oidc {
            auth,
            cache,
            asserted,
            link_counters,
            code_flow,
            writer,
            refresher: Some(refresher),
        })
    }

    /// Stop the refresher and the link writer.
    pub fn stop(&mut self) {
        self.cache.stop();
        if let Some(w) = self.writer.take() {
            w.stop();
        }
        if let Some(h) = self.refresher.take() {
            let _ = h.join();
        }
    }
}

impl Drop for Oidc {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampler_allows_one_per_slot_per_interval() {
        let mut s = Sampler::<2>::new(Duration::from_secs(60));
        let t0 = Instant::now();
        assert!(s.allow(0, t0));
        // A flood within the interval: nothing more for slot 0, while
        // slot 1 (another cause) still gets its line.
        for i in 0..10_000u64 {
            assert!(!s.allow(0, t0 + Duration::from_millis(i % 59_000)));
        }
        assert!(s.allow(1, t0 + Duration::from_secs(1)));
        assert!(!s.allow(1, t0 + Duration::from_secs(2)));
        assert!(s.allow(0, t0 + Duration::from_secs(60)));
        assert!(!s.allow(2, t0), "an unknown slot never logs");
    }
}
