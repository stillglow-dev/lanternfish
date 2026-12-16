//! Opt-in live contract test against a real Bitbucket Cloud workspace
//! (design §21.11, backlog R73). **Skipped** (and never touches the
//! network) unless both variables are set:
//!
//! - `LANTERNFISH_LIVE_BBCLOUD_WORKSPACE`: the workspace slug to read;
//! - `LANTERNFISH_LIVE_BBCLOUD_TOKEN_FILE`: path to a file (mode 0600)
//!   holding an API token of a workspace **admin** with `read:repository`,
//!   `read:workspace` and `read:user` (`:bitbucket` suffix): the `perms`
//!   identity.
//!
//! Optional (each unset one prints `INFO <id> not run: set …`):
//! - `LANTERNFISH_LIVE_BBCLOUD_API` (default `https://api.bitbucket.org`)
//!   and `LANTERNFISH_LIVE_BBCLOUD_GIT` (default `https://bitbucket.org`);
//! - `LANTERNFISH_LIVE_BBCLOUD_INVENTORY_TOKEN_FILE` and
//!   `LANTERNFISH_LIVE_BBCLOUD_INVENTORY_KIND` (`api`, the default, or
//!   `access`): a separate inventory identity that lists repos and runs
//!   git, as the R72 template configures it;
//! - `LANTERNFISH_LIVE_BBCLOUD_GIT_REPO`: the slug of one **small** repo
//!   for git over HTTPS (ls-remote and a fetch of its HEAD branch);
//! - `LANTERNFISH_LIVE_BBCLOUD_ADMIN_TOKEN_FILE`: an API token of a second
//!   workspace admin who holds **no** repo grant (stand question B1);
//! - `LANTERNFISH_LIVE_BBCLOUD_USER_TOKEN_FILE` and
//!   `LANTERNFISH_LIVE_BBCLOUD_USER_UUID`: one user's own token (an
//!   OAuth access token or an API token with scope `repository`; both go
//!   as Bearer, so the run cannot tell which) and account uuid (B3);
//! - `LANTERNFISH_LIVE_BBCLOUD_NOACCESS_TOKEN_FILE` and
//!   `LANTERNFISH_LIVE_BBCLOUD_NOACCESS_UUID`: the same for a workspace
//!   member with no repo access (B3, expected empty on both sides).
//!
//! Tokens are sent as Bearer (REST) or Basic with the adapter's fixed git
//! user name (git) and are never printed. No repo, ref or user name is
//! printed: only counts, classes and header values.
//!
//! The test is **read-only**: it never registers a hook or changes
//! anything. Every finding is one line, `PASS`, `FAIL` or `INFO`, then an
//! id and the finding, so the log can be pasted into a status note. The
//! run goes on after a failure and fails at the end if any line is `FAIL`.
//! Run it with `--no-capture` to see the lines on a passing run
//! (`docs/status/r80-bbc-live-prep.md`).
//!
//! The same contract runs offline against `fixtures/bbcloud/stand.json`
//! (the `offline_*` tests), which checks the comparisons and the report
//! lines, never the live answers.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::block_on;
use lanternfish_scm::advertise::{AdvertCaps, Advertiser, GitAdvertiser};
use lanternfish_scm::cred::{CredKind, CredentialRecord, IdentityRole, SecretRef};
use lanternfish_scm::error::{ErrorClass, HostError};
use lanternfish_scm::fetch::{
    FetchOutcome, FetcherConfig, HardenedFetcher, RefFetcher, scrub_git_stderr,
};
use lanternfish_scm::gitx::{GitCred, GitOptions};
use lanternfish_scm::host::{BoxFut, CodeHost, Identity, UserCredHandle};
use lanternfish_scm::hosts::bbcloud::wire::norm_uuid;
use lanternfish_scm::hosts::bbcloud::{
    BbcConfig, BbcCred, BbcHost, BbcIdentity, BbcRole, LimitSignal, OAuthGrant, WorkspaceSweep,
    loss,
};
use lanternfish_scm::http::{
    HeaderValue, Request, Response, Transport, TransportError, UreqTransport, origin_of,
};
use lanternfish_scm::model::{
    HostAccount, HostId, IdentityId, LossReason, PermSnapshot, RepoKey, RepoMeta, SnapshotScope,
    Subject, UnixMillis, Visibility,
};

const WORKSPACE: &str = "LANTERNFISH_LIVE_BBCLOUD_WORKSPACE";
const TOKEN_FILE: &str = "LANTERNFISH_LIVE_BBCLOUD_TOKEN_FILE";
const API: &str = "LANTERNFISH_LIVE_BBCLOUD_API";
const GIT: &str = "LANTERNFISH_LIVE_BBCLOUD_GIT";
const INVENTORY_TOKEN_FILE: &str = "LANTERNFISH_LIVE_BBCLOUD_INVENTORY_TOKEN_FILE";
const INVENTORY_KIND: &str = "LANTERNFISH_LIVE_BBCLOUD_INVENTORY_KIND";
const GIT_REPO: &str = "LANTERNFISH_LIVE_BBCLOUD_GIT_REPO";
const ADMIN_TOKEN_FILE: &str = "LANTERNFISH_LIVE_BBCLOUD_ADMIN_TOKEN_FILE";
const USER_TOKEN_FILE: &str = "LANTERNFISH_LIVE_BBCLOUD_USER_TOKEN_FILE";
const USER_UUID: &str = "LANTERNFISH_LIVE_BBCLOUD_USER_UUID";
const NOACCESS_TOKEN_FILE: &str = "LANTERNFISH_LIVE_BBCLOUD_NOACCESS_TOKEN_FILE";
const NOACCESS_UUID: &str = "LANTERNFISH_LIVE_BBCLOUD_NOACCESS_UUID";

/// The fetch cap for the git check: the repo named by `GIT_REPO` must be
/// smaller (a seeded repo of a few files is).
const GIT_FETCH_CAP: u64 = 64 << 20;

// ---------------------------------------------------------------------------
// Report

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Pass,
    Fail,
    Info,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Finding {
    status: Status,
    id: &'static str,
    text: String,
}

impl Finding {
    fn new(status: Status, id: &'static str, text: impl Into<String>) -> Self {
        Self {
            status,
            id,
            text: text.into(),
        }
    }
    fn line(&self) -> String {
        let s = match self.status {
            Status::Pass => "PASS",
            Status::Fail => "FAIL",
            Status::Info => "INFO",
        };
        format!("{s} {} {}", self.id, self.text)
    }
}

/// The findings of one run, printed as they arrive (a crash still leaves
/// the lines before it).
#[derive(Debug, Default)]
struct Report {
    findings: Vec<Finding>,
}

impl Report {
    fn push(&mut self, f: Finding) {
        eprintln!("{}", f.line());
        self.findings.push(f);
    }
    fn add(&mut self, status: Status, id: &'static str, text: impl Into<String>) {
        self.push(Finding::new(status, id, text));
    }
    fn pass(&mut self, id: &'static str, text: impl Into<String>) {
        self.add(Status::Pass, id, text);
    }
    fn fail(&mut self, id: &'static str, text: impl Into<String>) {
        self.add(Status::Fail, id, text);
    }
    fn info(&mut self, id: &'static str, text: impl Into<String>) {
        self.add(Status::Info, id, text);
    }
    fn check(&mut self, ok: bool, id: &'static str, text: impl Into<String>) {
        self.add(if ok { Status::Pass } else { Status::Fail }, id, text);
    }
    fn count(&self, s: Status) -> usize {
        self.findings.iter().filter(|f| f.status == s).count()
    }
    fn summary(&self) -> String {
        format!(
            "{} PASS, {} FAIL, {} INFO",
            self.count(Status::Pass),
            self.count(Status::Fail),
            self.count(Status::Info)
        )
    }
}

/// An error as a report may print it: its class and a detail with ref
/// names and quoted text redacted ([`scrub_git_stderr`]). Adapter errors
/// never carry a token (REST tokens are sensitive headers; git errors are
/// scrubbed with the credential).
fn err_text(e: &HostError) -> String {
    format!("{:?}: {}", e.class(), scrub(&e.to_string()))
}

/// Text from the adapter or git as a line may carry it: quoted words
/// (workspace slugs, URLs, ref names) and `refs/` words redacted by
/// [`scrub_git_stderr`], then every uuid, braced or percent-encoded,
/// replaced by `<uuid>`.
fn scrub(text: &str) -> String {
    let mut s = scrub_git_stderr(text);
    for (open, close) in [("{", "}"), ("%7B", "%7D"), ("%7b", "%7d")] {
        let mut out = String::new();
        let mut rest = s.as_str();
        while let Some(i) = rest.find(open) {
            let after = &rest[i + open.len()..];
            match after.find(close) {
                Some(j) => {
                    out.push_str(&rest[..i]);
                    out.push_str("<uuid>");
                    rest = &after[j + close.len()..];
                }
                None => break,
            }
        }
        out.push_str(rest);
        s = out;
    }
    s
}

/// Whether an anonymous `ls-remote` failure is an authentication refusal
/// (not a network or git failure). Bitbucket answers a private repo
/// without credentials with 401 or 404; git, with prompts disabled, then
/// cannot ask for a user name.
fn auth_refusal(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    [
        "could not read username",
        "terminal prompts disabled",
        "authentication failed",
        "repository not found",
        "returned error: 401",
        "returned error: 403",
        "returned error: 404",
    ]
    .iter()
    .any(|m| t.contains(m))
        // Since R77 the advertiser reports git's refusal as fixed text.
        || t.contains(&lanternfish_scm::gitx::GitFailure::Auth.as_str().to_ascii_lowercase())
}

/// Whether two token files hold the same token (compared, never printed).
fn same_token(a: &SecretRef, b: &SecretRef) -> Result<bool, String> {
    let (a, b) = (
        a.resolve().map_err(|e| e.to_string())?,
        b.resolve().map_err(|e| e.to_string())?,
    );
    Ok(a.expose().trim() == b.expose().trim())
}

// ---------------------------------------------------------------------------
// Metering transport

/// Rate-limit headers of one response: every `x-ratelimit-*` header and
/// `retry-after`, names lower-cased, values as sent.
fn rate_limit_headers(headers: &[(String, String)]) -> Vec<(String, String)> {
    headers
        .iter()
        .map(|(n, v)| (n.to_ascii_lowercase(), v.trim().to_string()))
        .filter(|(n, _)| n.starts_with("x-ratelimit") || n == "retry-after")
        .collect()
}

/// Counts REST calls and records rate-limit header values (at most 8
/// distinct values per header), so the run reports its own REST cost and
/// what Bitbucket said about limits.
#[derive(Debug)]
struct Meter {
    inner: Arc<dyn Transport>,
    calls: AtomicU64,
    headers: Mutex<BTreeMap<String, BTreeSet<String>>>,
    with_headers: AtomicU64,
}

impl Meter {
    fn new(inner: Arc<dyn Transport>) -> Self {
        Self {
            inner,
            calls: AtomicU64::new(0),
            headers: Mutex::new(BTreeMap::new()),
            with_headers: AtomicU64::new(0),
        }
    }
    fn calls(&self) -> u64 {
        self.calls.load(Ordering::Relaxed)
    }
    fn record(&self, r: &Response) {
        let h = rate_limit_headers(&r.headers);
        if h.is_empty() {
            return;
        }
        self.with_headers.fetch_add(1, Ordering::Relaxed);
        let mut seen = self.headers.lock().unwrap();
        for (n, v) in h {
            let vals = seen.entry(n).or_default();
            if vals.len() < 8 {
                vals.insert(v);
            }
        }
    }
}

impl Transport for Meter {
    fn origin(&self) -> &str {
        self.inner.origin()
    }
    fn send<'a>(&'a self, req: Request) -> BoxFut<'a, Result<Response, TransportError>> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            let r = self.inner.send(req).await;
            if let Ok(resp) = &r {
                self.record(resp);
            }
            r
        })
    }
}

/// One line per bucket the adapter learned a limit for: the distinct
/// `X-RateLimit-Limit` values and whether `NearLimit` was ever set.
fn limit_summary(signals: &[LimitSignal]) -> Vec<Finding> {
    let mut by: BTreeMap<String, (BTreeSet<String>, bool, usize)> = BTreeMap::new();
    for s in signals {
        let e = by.entry(s.bucket.0.clone()).or_default();
        if let Some(l) = s.limit {
            e.0.insert(format!("{l}"));
        }
        e.1 |= s.near_limit;
        e.2 += 1;
    }
    by.into_iter()
        .map(|(b, (limits, near, n))| {
            let limits = if limits.is_empty() {
                "none".to_string()
            } else {
                limits.into_iter().collect::<Vec<_>>().join(",")
            };
            Finding::new(
                Status::Info,
                "RL",
                format!(
                    "bucket {b}: X-RateLimit-Limit {limits}; NearLimit seen {near}; {n} responses"
                ),
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Comparisons (pure; checked offline)

/// B5: whether the bulk sweep (`sort=repository.created_on`) was accepted.
fn sweep_finding(ws: usize, r: &Result<WorkspaceSweep, HostError>) -> Finding {
    match r {
        Ok(s) => Finding::new(
            Status::Pass,
            "B5",
            format!(
                "workspace #{ws}: permission sweep with sort=repository.created_on accepted and paged under the next-link guard ({} snapshots)",
                s.snapshots.len()
            ),
        ),
        Err(e) => Finding::new(
            Status::Fail,
            "B5",
            format!(
                "workspace #{ws}: permission sweep with sort=repository.created_on refused or broken: {}",
                err_text(e)
            ),
        ),
    }
}

/// Private repos whose snapshot grants `account`.
fn granted_private(snaps: &[PermSnapshot], account: &str) -> BTreeSet<RepoKey> {
    let me = Subject::Account(account.to_string());
    snaps
        .iter()
        .filter(|s| s.visibility == Some(Visibility::Private))
        .filter(|s| s.grants.iter().any(|g| g.subject == me))
        .filter_map(|s| match &s.scope {
            SnapshotScope::Repo { repo } => Some(repo.clone()),
            _ => None,
        })
        .collect()
}

fn private_keys(repos: &[RepoMeta]) -> BTreeSet<RepoKey> {
    repos
        .iter()
        .filter(|m| m.visibility == Visibility::Private)
        .map(|m| m.key.clone())
        .collect()
}

/// B1: the private repos an admin actually reads (their own listing)
/// against the private repos the effective endpoint grants them.
fn b1_finding(who: &str, reads: &BTreeSet<RepoKey>, granted: &BTreeSet<RepoKey>) -> Finding {
    let missing = reads.difference(granted).count();
    let extra = granted.difference(reads).count();
    let counts = format!(
        "{who}: reads {} private repos, effective rows grant {}; read but not granted {missing}, granted but not read {extra}",
        reads.len(),
        granted.len()
    );
    if reads.is_empty() {
        // Not determinable, and a FAIL rather than an INFO: R73 exists to
        // answer B1, so a run that cannot must not end green.
        Finding::new(
            Status::Fail,
            "B1",
            format!(
                "{counts}: nothing to compare: the admin reads no private repo; seed a private repo with no grant"
            ),
        )
    } else if extra > 0 {
        Finding::new(
            Status::Fail,
            "B1",
            format!(
                "{counts}: the effective endpoint grants repos the admin's own listing lacks (over-grant direction)"
            ),
        )
    } else if missing > 0 {
        Finding::new(
            Status::Fail,
            "B1",
            format!(
                "{counts}: effective rows omit admin reads (under-grant; false negatives until user-centric sync covers them)"
            ),
        )
    } else {
        Finding::new(
            Status::Pass,
            "B1",
            format!("{counts}: effective rows include the admin's reads"),
        )
    }
}

/// B3: a delegated user's own listing against the effective grants.
fn b3_finding(
    who: &str,
    listed: &BTreeSet<RepoKey>,
    granted: &BTreeSet<RepoKey>,
    expect_empty: bool,
) -> Finding {
    let only_listed = listed.difference(granted).count();
    let only_granted = granted.difference(listed).count();
    let counts = format!(
        "{who}: user listing {} private repos, effective endpoint grants {}; only listed {only_listed}, only granted {only_granted}",
        listed.len(),
        granted.len()
    );
    if expect_empty && (!listed.is_empty() || !granted.is_empty()) {
        Finding::new(
            Status::Fail,
            "B3",
            format!("{counts}: a user with no access must see and be granted nothing"),
        )
    } else if !expect_empty && listed.is_empty() && granted.is_empty() {
        Finding::new(
            Status::Fail,
            "B3",
            format!(
                "{counts}: nothing to compare: the user reads no private repo; seed their direct, group and project grants"
            ),
        )
    } else if only_granted > 0 {
        Finding::new(
            Status::Fail,
            "B3",
            format!(
                "{counts}: grants the user's own listing lacks; with user_listing_denies on they become deny evidence (suspended)"
            ),
        )
    } else if only_listed > 0 {
        Finding::new(
            Status::Fail,
            "B3",
            format!("{counts}: the effective endpoint omits repos the user reads (under-grant)"),
        )
    } else {
        Finding::new(
            Status::Pass,
            "B3",
            format!("{counts}: listing and effective grants agree"),
        )
    }
}

// ---------------------------------------------------------------------------
// The contract

/// A second workspace admin with no repo grant, as its own host (inventory
/// role) so its listing is its actual reads.
struct Admin {
    host: BbcHost,
    id: Identity,
    secret: SecretRef,
}

struct User {
    label: &'static str,
    identity: IdentityId,
    uuid: String,
    expect_empty: bool,
}

struct GitPlan {
    slug: String,
    scratch: PathBuf,
}

struct Ctx<'a> {
    host: &'a BbcHost,
    meter: &'a Meter,
    host_id: HostId,
    perms: Identity,
    perms_secret: SecretRef,
    inv: Identity,
    /// `Some` when the inventory identity is separate from `perms`.
    inv_cred: Option<(SecretRef, BbcCred)>,
    admin: Option<Admin>,
    users: Vec<User>,
    /// B3 lines for delegated users the run was not given.
    b3_not_run: Vec<String>,
    git: Option<GitPlan>,
}

/// One GET outside the adapter (through the meter, so it is counted),
/// with the token as Bearer.
fn raw_get(meter: &Meter, secret: &SecretRef, path: &str) -> Result<Response, String> {
    let token = secret.resolve().map_err(|e| e.to_string())?;
    let mut req = Request::get(path);
    req.headers.push((
        "Authorization".into(),
        HeaderValue::sensitive(format!("Bearer {}", token.expose().trim())),
    ));
    block_on(meter.send(req)).map_err(|e| e.to_string())
}

/// `/2.0/user` with a token: the account uuid, normalised.
fn whoami(meter: &Meter, secret: &SecretRef) -> Result<String, String> {
    let r = raw_get(meter, secret, "/2.0/user")?;
    if r.status != 200 {
        return Err(format!("/2.0/user answered {}", r.status));
    }
    let v: serde_json::Value = serde_json::from_slice(&r.body).map_err(|e| e.to_string())?;
    v["uuid"]
        .as_str()
        .and_then(norm_uuid)
        .ok_or_else(|| "/2.0/user: no account uuid".into())
}

/// B5's second half: whether the sorted permission page carries `size`
/// (the paging guard's row count check needs it), from one raw page.
fn size_finding(status: u16, body: &[u8]) -> Finding {
    let v: Option<serde_json::Value> = serde_json::from_slice(body).ok();
    match (
        status,
        v.as_ref().map(|v| v.get("size").and_then(|s| s.as_u64())),
    ) {
        (200, Some(Some(n))) => Finding::new(
            Status::Pass,
            "B5",
            format!("the sorted permission page returns size ({n} rows)"),
        ),
        (200, _) => Finding::new(
            Status::Info,
            "B5",
            "the sorted permission page returns no size: the guard cannot check the row count on the last page",
        ),
        (s, _) => Finding::new(
            Status::Fail,
            "B5",
            format!("the sorted permission page (pagelen=1) answered {s}"),
        ),
    }
}

fn list_all(host: &BbcHost, id: &Identity) -> Result<Vec<RepoMeta>, HostError> {
    let mut out = Vec::new();
    let mut page = None;
    loop {
        let p = block_on(host.list_repos(id, page))?;
        out.extend(p.items);
        match p.next {
            Some(n) => page = Some(n),
            None => return Ok(out),
        }
    }
}

fn credential(
    id: &IdentityId,
    host: &HostId,
    kind: CredKind,
    secret: &SecretRef,
) -> CredentialRecord {
    CredentialRecord {
        id: id.clone(),
        host: host.clone(),
        role: IdentityRole::Sync,
        principal: None,
        kind,
        secret: secret.clone(),
        scopes: vec![],
        expires_at: None,
    }
}

/// Validate a credential as registration would. `Ok` carries the
/// warnings; `Err` the (scrubbed) reason it was refused.
fn check_credential(host: &BbcHost, rec: &CredentialRecord) -> Result<Vec<String>, String> {
    match block_on(host.validate_credential(rec)) {
        Ok(rep) if rep.accepted => Ok(rep.warnings.iter().map(|w| scrub(w)).collect()),
        Ok(rep) => Err(format!("refused: {}", scrub(&rep.rejections.join("; ")))),
        Err(e) => Err(format!("check failed: {}", err_text(&e))),
    }
}

fn validate(r: &mut Report, host: &BbcHost, rec: &CredentialRecord, what: &str) {
    match check_credential(host, rec) {
        Ok(w) if w.is_empty() => r.pass("CRED", format!("{what} credential accepted")),
        Ok(w) => r.pass(
            "CRED",
            format!("{what} credential accepted; warnings: {}", w.join("; ")),
        ),
        Err(e) => r.fail("CRED", format!("{what} credential {e}")),
    }
}

/// Per-phase REST cost, and the limits the adapters learned meanwhile.
struct Phases<'a> {
    meter: &'a Meter,
    hosts: Vec<&'a BbcHost>,
    last: u64,
    signals: Vec<LimitSignal>,
}

impl Phases<'_> {
    fn end(&mut self, r: &mut Report, name: &str) {
        let now = self.meter.calls();
        r.info("COST", format!("{name}: {} REST calls", now - self.last));
        self.last = now;
        for h in &self.hosts {
            self.signals.extend(h.drain_limit_signals());
        }
    }
}

/// Run the whole contract.
fn run_contract(c: &Ctx<'_>, r: &mut Report) {
    let mut ph = Phases {
        meter: c.meter,
        hosts: std::iter::once(c.host)
            .chain(c.admin.as_ref().map(|a| &a.host))
            .collect(),
        last: c.meter.calls(),
        signals: Vec::new(),
    };

    // 1. Credentials, as registration would check them, and the separate
    //    inventory identity.
    validate(
        r,
        c.host,
        &credential(&c.perms.id, &c.host_id, CredKind::ApiToken, &c.perms_secret),
        "perms (workspace admin API token)",
    );
    match &c.inv_cred {
        Some((secret, cred)) => {
            let kind = match cred {
                BbcCred::AccessToken => CredKind::GroupOrProjectToken,
                _ => CredKind::ApiToken,
            };
            validate(
                r,
                c.host,
                &credential(&c.inv.id, &c.host_id, kind, secret),
                &format!("inventory ({cred:?})"),
            );
            match same_token(secret, &c.perms_secret) {
                Ok(same) => r.check(
                    !same,
                    "INV",
                    "inventory and perms tokens differ (compared, not printed)",
                ),
                Err(e) => r.fail("INV", format!("token files unreadable: {e}")),
            }
            if *cred == BbcCred::AccessToken {
                r.info(
                    "INV",
                    "the inventory is an access token: it has no account to compare (CRED checked that /2.0/user refuses it)",
                );
            } else {
                match (whoami(c.meter, secret), whoami(c.meter, &c.perms_secret)) {
                    (Ok(a), Ok(b)) => r.check(
                        a != b,
                        "INV",
                        "inventory and perms tokens belong to different accounts (uuids compared, not printed)",
                    ),
                    (Err(e), _) | (_, Err(e)) => {
                        r.fail("INV", format!("account uuid: {}", scrub(&e)))
                    }
                }
            }
            let rest: BTreeSet<_> = c
                .host
                .default_buckets()
                .into_iter()
                .map(|b| b.id.0)
                .filter(|b| b.starts_with("rest:"))
                .collect();
            r.check(
                rest.len() == 2,
                "INV",
                format!(
                    "the adapter meters the two identities in separate REST buckets ({} rest buckets)",
                    rest.len()
                ),
            );
        }
        None => r.info(
            "INV",
            format!(
                "not run: set {INVENTORY_TOKEN_FILE} (and {INVENTORY_KIND}) for a separate inventory identity; inventory falls back to perms"
            ),
        ),
    }
    ph.end(r, "credential checks");

    // 2. The whole listing under the paging guard (inventory identity).
    let repos = match list_all(c.host, &c.inv) {
        Ok(v) => v,
        Err(e) => {
            r.fail(
                "LIST",
                format!("inventory listing failed: {}", err_text(&e)),
            );
            ph.end(r, "listing");
            finish(c, r, &ph.signals);
            return;
        }
    };
    let private = private_keys(&repos);
    r.pass(
        "LIST",
        format!(
            "inventory identity listed {} repos ({} private) under the paging guard",
            repos.len(),
            private.len()
        ),
    );
    ph.end(r, "listing");

    // 3. The bulk effective sweep per workspace (B5).
    let mut snaps: Vec<PermSnapshot> = Vec::new();
    let mut swept = true;
    for ws in 0..c.host.workspace_count() {
        let before = UnixMillis::now();
        let res = block_on(c.host.sweep_perms(&c.perms, ws));
        r.push(sweep_finding(ws, &res));
        let Ok(sweep) = res else {
            swept = false;
            continue;
        };
        let listed = repos
            .iter()
            .filter(|m| c.host.workspace_of(&m.key.repo) == Some(ws))
            .count();
        r.check(
            sweep.skipped.is_empty(),
            "SWEEP",
            format!(
                "workspace #{ws}: every listed repo has a snapshot ({} skipped)",
                sweep.skipped.len()
            ),
        );
        r.check(
            sweep.snapshots.len() == listed,
            "SWEEP",
            format!(
                "workspace #{ws}: {} snapshots for {listed} listed repos",
                sweep.snapshots.len()
            ),
        );
        let now = UnixMillis::now();
        let dated = sweep
            .snapshots
            .iter()
            .all(|s| s.as_of.0 > 0 && s.as_of <= now && s.as_of <= before);
        r.check(
            dated,
            "SWEEP",
            format!("workspace #{ws}: snapshots dated no later than the listing rows"),
        );
        let lossy_ok = sweep.snapshots.iter().all(|s| {
            s.complete || s.lossy == vec![LossReason::Other(loss::EMPTY_EFFECTIVE.into())]
        });
        r.check(
            lossy_ok,
            "SWEEP",
            format!("workspace #{ws}: incomplete snapshots are empty_effective only"),
        );
        let subjects_ok = sweep.snapshots.iter().all(|s| {
            s.grants
                .iter()
                .all(|g| matches!(g.subject, Subject::Account(_) | Subject::Anonymous))
        });
        r.check(
            subjects_ok,
            "SWEEP",
            format!("workspace #{ws}: grants name accounts or Anonymous only"),
        );
        let empty = sweep.snapshots.iter().filter(|s| !s.complete).count();
        let rows: usize = sweep.snapshots.iter().map(|s| s.grants.len()).sum();
        r.info(
            "SWEEP",
            format!(
                "workspace #{ws}: {rows} grants; {empty} private repos with no granting row (B1 if admins are missing)"
            ),
        );
        snaps.extend(sweep.snapshots);
    }
    if let Some((_, Some(u))) = c.host.workspace_uuids().first() {
        let path = format!(
            "/2.0/workspaces/{}/permissions/repositories?pagelen=1&sort=repository.created_on&page=1",
            u.replace('{', "%7B").replace('}', "%7D")
        );
        match raw_get(c.meter, &c.perms_secret, &path) {
            Ok(resp) => r.push(size_finding(resp.status, &resp.body)),
            Err(e) => r.fail("B5", format!("sorted permission page: {e}")),
        }
    }
    // TODO(R73): stand questions B2 (`q=user.uuid=` on the bulk endpoint)
    // and B4 (does a privacy flip change `updated_on`) are not probed; B4
    // needs a write to the workspace, which this test never makes.
    if swept {
        r.info(
            "B5",
            "accepted is not honoured: snapshots carry no created_on, so this run cannot tell whether the order was applied",
        );
    }
    r.info(
        "SWEEP",
        format!(
            "discovery hints (rows for repos the listing lacks): {}",
            c.host.take_discovered().len()
        ),
    );
    ph.end(r, "permission sweep");

    // 4. The per-repo endpoint agrees with the bulk one on one repo.
    let probe = snaps
        .iter()
        .find(|s| s.visibility == Some(Visibility::Private) && s.complete)
        .or_else(|| snaps.first());
    match probe {
        Some(first) => {
            let SnapshotScope::Repo { repo } = &first.scope else {
                unreachable!("repo sweep snapshots are repo-scoped")
            };
            match block_on(c.host.sync_perms_repo(&c.perms, &repo.repo)) {
                Ok(one) => {
                    let a: BTreeSet<_> = first.grants.iter().map(|g| &g.subject).collect();
                    let b: BTreeSet<_> = one.grants.iter().map(|g| &g.subject).collect();
                    r.check(
                        a == b,
                        "REPO",
                        format!(
                            "per-repo and bulk effective permissions agree on one repo ({} and {} subjects)",
                            b.len(),
                            a.len()
                        ),
                    );
                }
                Err(e) => r.fail("REPO", format!("per-repo sync failed: {}", err_text(&e))),
            }
        }
        None => r.info("REPO", "not run: no snapshot to compare"),
    }
    ph.end(r, "per-repo permissions");

    // 5. confirm_git_location under the inventory identity.
    let git_repo = c.git.as_ref().and_then(|g| {
        let tail = format!("/{}.git", g.slug);
        repos.iter().find(|m| m.clone_url.ends_with(&tail))
    });
    if c.git.is_some() && git_repo.is_none() {
        r.fail(
            "GIT",
            format!("the repo named by {GIT_REPO} is not in the inventory listing"),
        );
    }
    let target = git_repo
        .or_else(|| repos.iter().find(|m| m.visibility == Visibility::Private))
        .or_else(|| repos.first());
    match target {
        Some(t) => {
            match block_on(c.host.confirm_git_location(&c.inv, t, &t.clone_url)) {
                Ok(()) => r.pass("LOC", "confirm_git_location accepts a repo's own clone URL"),
                Err(e) => r.fail(
                    "LOC",
                    format!(
                        "confirm_git_location refused a repo's own clone URL: {}",
                        err_text(&e)
                    ),
                ),
            }
            match repos.iter().find(|m| m.clone_url != t.clone_url) {
                Some(other) => {
                    match block_on(c.host.confirm_git_location(&c.inv, t, &other.clone_url)) {
                        Err(e) if e.class() == ErrorClass::Transient => r.pass(
                            "LOC",
                            "confirm_git_location refuses another repo's clone URL (Transient)",
                        ),
                        Err(e) => r.fail(
                            "LOC",
                            format!(
                                "another repo's clone URL refused with the wrong class: {}",
                                err_text(&e)
                            ),
                        ),
                        Ok(()) => r.fail(
                            "LOC",
                            "confirm_git_location accepted another repo's clone URL",
                        ),
                    }
                }
                None => r.info("LOC", "not run: one repo only; seed at least two"),
            }
        }
        None => r.info("LOC", "not run: the listing is empty"),
    }
    ph.end(r, "confirm_git_location");

    // 6. Git over HTTPS with the inventory token.
    match (&c.git, git_repo) {
        (Some(g), Some(repo)) => git_checks(c, r, g, repo),
        (Some(_), None) => {}
        (None, _) => r.info(
            "GIT",
            format!("not run: set {GIT_REPO} to a small private repo's slug"),
        ),
    }

    // 7. B1: admins' effective rows against their actual reads.
    match whoami(c.meter, &c.perms_secret) {
        Ok(me) if swept => {
            let g = granted_private(&snaps, &me);
            r.info(
                "B1",
                format!(
                    "perms account: effective rows grant {} of {} listed private repos (it may hold direct grants, so this is not the B1 answer)",
                    g.len(),
                    private.len()
                ),
            );
        }
        Ok(_) => {}
        Err(e) => r.fail("B1", format!("perms account uuid: {e}")),
    }
    match (&c.admin, swept) {
        (Some(a), true) => b1_admin(c, r, a, &snaps),
        (Some(_), false) => r.info("B1", "not run: the sweep failed"),
        (None, _) => r.info(
            "B1",
            format!("not run: set {ADMIN_TOKEN_FILE} to a workspace admin with no repo grant"),
        ),
    }
    ph.end(r, "B1");

    // 8. B3: delegated users' own listings against the effective grants.
    // An incomplete listing gives no verdict: comparing part of a listing
    // would read as an answer it is not.
    for line in &c.b3_not_run {
        r.info("B3", line.clone());
    }
    for u in &c.users {
        if !swept {
            r.info("B3", format!("{}: not run: the sweep failed", u.label));
            continue;
        }
        let res = block_on(c.host.sync_perms_user(&UserCredHandle {
            identity: u.identity.clone(),
            account: HostAccount {
                host: c.host_id.clone(),
                account: u.uuid.clone(),
            },
        }));
        match res {
            Ok(s) if !s.complete => r.fail(
                "B3",
                format!(
                    "{}: user listing incomplete ({}); no verdict",
                    u.label,
                    scrub(&format!("{:?}", s.lossy))
                ),
            ),
            Ok(s) => {
                let listed: BTreeSet<_> = s.grants.iter().map(|g| g.unit.repo().clone()).collect();
                r.push(b3_finding(
                    u.label,
                    &listed,
                    &granted_private(&snaps, &u.uuid),
                    u.expect_empty,
                ));
            }
            Err(e) => r.fail(
                "B3",
                format!("{}: user listing failed: {}", u.label, err_text(&e)),
            ),
        }
    }
    ph.end(r, "B3");

    finish(c, r, &ph.signals);
}

/// B1 with the extra admin: their credential must pass the `perms` checks
/// (workspace admin, permissions readable), they must be another account
/// with another token than `perms`, and only then is their own listing
/// compared with what the effective rows grant them.
fn b1_admin(c: &Ctx<'_>, r: &mut Report, a: &Admin, snaps: &[PermSnapshot]) {
    if let Err(e) = check_credential(
        &a.host,
        &credential(&a.id.id, &c.host_id, CredKind::ApiToken, &a.secret),
    ) {
        r.fail(
            "B1",
            format!(
                "the B1 account is not a workspace admin, or its token was refused: {e}; no verdict"
            ),
        );
        return;
    }
    if same_token(&a.secret, &c.perms_secret).unwrap_or(true) {
        r.fail(
            "B1",
            "the B1 token is the perms token (or unreadable); no verdict",
        );
        return;
    }
    let uuid = match (whoami(c.meter, &a.secret), whoami(c.meter, &c.perms_secret)) {
        (Ok(a), Ok(p)) if a != p => a,
        (Ok(_), Ok(_)) => {
            r.fail("B1", "the B1 account is the perms account; no verdict");
            return;
        }
        (Err(e), _) | (_, Err(e)) => {
            r.fail("B1", format!("account uuid: {}; no verdict", scrub(&e)));
            return;
        }
    };
    r.pass(
        "B1",
        "the B1 account is a workspace admin, distinct from perms (credential checked)",
    );
    match list_all(&a.host, &a.id) {
        Ok(own) => r.push(b1_finding(
            "admin with no repo grant",
            &private_keys(&own),
            &granted_private(snaps, &uuid),
        )),
        Err(e) => r.fail("B1", format!("admin listing failed: {}", err_text(&e))),
    }
}

fn finish(c: &Ctx<'_>, r: &mut Report, signals: &[LimitSignal]) {
    // 9. Rate-limit headers, as the adapter learned them and as sent.
    let learned = limit_summary(signals);
    if learned.is_empty() {
        r.info(
            "RL",
            "the adapter learned no X-RateLimit-Limit or NearLimit from any response",
        );
    }
    for f in learned {
        r.push(f);
    }
    let seen = c.meter.headers.lock().unwrap().clone();
    let n = c.meter.with_headers.load(Ordering::Relaxed);
    if seen.is_empty() {
        r.info(
            "RL",
            format!(
                "no X-RateLimit-* or Retry-After header on any of {} responses",
                c.meter.calls()
            ),
        );
    }
    for (name, vals) in seen {
        r.info(
            "RL",
            format!(
                "{name}: {} ({n} of {} responses carried rate-limit headers)",
                vals.into_iter().collect::<Vec<_>>().join(", "),
                c.meter.calls()
            ),
        );
    }
    r.info("COST", format!("total: {} REST calls", c.meter.calls()));
}

/// ls-remote with and without the inventory credential, then a fetch of
/// the HEAD branch through the daemon's hardened fetcher.
fn git_checks(c: &Ctx<'_>, r: &mut Report, g: &GitPlan, repo: &RepoMeta) {
    let user = match c.inv_cred.as_ref().map(|(_, k)| *k) {
        Some(BbcCred::AccessToken) => "x-token-auth",
        _ => "x-bitbucket-api-token-auth",
    };
    let (remote, cred) = match (c.host.git_remote(repo, &c.inv), c.host.git_cred(&c.inv.id)) {
        (Ok(remote), Ok(cred)) => (remote, cred),
        (Err(e), _) | (_, Err(e)) => {
            r.fail("GIT", format!("git remote or credential: {}", err_text(&e)));
            return;
        }
    };
    let opts = GitOptions::new(g.scratch.join("scratch"));
    let adv = GitAdvertiser {
        opts: opts.clone(),
        caps: AdvertCaps::default(),
    };
    let known = Arc::new(BTreeSet::new());
    let ad = match adv.advertise(&remote, &cred, &known) {
        Ok(a) => {
            r.pass(
                "GIT",
                format!(
                    "ls-remote over HTTPS with the inventory token (Basic, user {user}): {} refs, HEAD {}",
                    a.tips.len(),
                    if a.head.is_some() {
                        "advertised"
                    } else {
                        "not advertised"
                    }
                ),
            );
            a
        }
        Err(e) => {
            r.fail(
                "GIT",
                format!(
                    "ls-remote with the inventory token (user {user}) failed: {}",
                    err_text(&e)
                ),
            );
            return;
        }
    };
    if repo.visibility == Visibility::Private {
        match adv.advertise(&remote, &GitCred::none(), &known) {
            Err(e) if auth_refusal(&e.to_string()) => r.pass(
                "GIT",
                "ls-remote without a credential is refused (authentication) on the private repo",
            ),
            Err(e) => r.fail(
                "GIT",
                format!(
                    "ls-remote without a credential failed, but not with an authentication refusal: {}",
                    err_text(&e)
                ),
            ),
            Ok(_) => r.fail(
                "GIT",
                "ls-remote without a credential read a repo listed as private",
            ),
        }
    } else {
        r.info(
            "GIT",
            "the git repo is public, so the no-credential refusal was not checked; name a private repo",
        );
    }
    let Some(want) = ad.head.clone().or_else(|| {
        ad.tips
            .iter()
            .find(|t| t.name.starts_with("refs/heads/"))
            .map(|t| t.name.clone())
    }) else {
        r.fail(
            "GIT",
            "the repo advertises no branch to fetch; seed one commit",
        );
        return;
    };
    let fetcher = HardenedFetcher::new(FetcherConfig::new(g.scratch.join("mirrors"), opts));
    let fetched = fetcher.ensure_mirror(&repo.key).and_then(|m| {
        let _lock = fetcher.lock(&m)?;
        let out = fetcher.fetch_refs(
            &m,
            &remote.url,
            std::slice::from_ref(&want),
            &cred,
            GIT_FETCH_CAP,
        )?;
        Ok((m, out))
    });
    match fetched {
        Ok((m, FetchOutcome::Done)) => {
            let advertised = ad
                .tips
                .iter()
                .find(|t| t.name == want)
                .map(|t| t.oid.clone());
            let local = fetcher
                .local_tips(&m)
                .ok()
                .and_then(|t| t.get(&want).map(|l| l.tip.oid.clone()));
            r.check(
                advertised.is_some() && advertised == local,
                "GIT",
                "fetch of the HEAD branch with the inventory token through the hardened fetcher; the mirror holds the advertised tip",
            );
        }
        Ok((_, FetchOutcome::OverCap(_))) => r.fail(
            "GIT",
            format!(
                "the git repo is over {} MiB; name a smaller one",
                GIT_FETCH_CAP >> 20
            ),
        ),
        Err(e) => r.fail(
            "GIT",
            format!("fetch with the inventory token failed: {}", err_text(&e)),
        ),
    }
}

// ---------------------------------------------------------------------------
// Live entry point

/// A token file must be a regular file readable by its owner only.
fn token_file(var: &str) -> PathBuf {
    let p = PathBuf::from(std::env::var(var).unwrap());
    let md = std::fs::metadata(&p).unwrap_or_else(|e| panic!("{var}: {e}"));
    assert!(md.is_file(), "{var} is not a regular file");
    assert_eq!(
        md.permissions().mode() & 0o077,
        0,
        "{var} must be mode 0600 or stricter"
    );
    p
}

fn https_origin(var: &str, default: &str) -> String {
    let url = std::env::var(var).unwrap_or_else(|_| default.into());
    let origin = origin_of(&url)
        .unwrap_or_else(|| panic!("{var} must be an http(s) origin without userinfo"));
    assert!(
        origin.starts_with("https://"),
        "{var}: refusing a non-https origin"
    );
    origin
}

#[test]
fn live_workspace_contract() {
    let (Ok(ws), true) = (
        std::env::var(WORKSPACE),
        std::env::var_os(TOKEN_FILE).is_some(),
    ) else {
        eprintln!(
            "skipped: set {WORKSPACE} and {TOKEN_FILE} to run the live Bitbucket Cloud contract test"
        );
        return;
    };
    let origin = https_origin(API, "https://api.bitbucket.org");
    let git_base = https_origin(GIT, "https://bitbucket.org");
    let host_id = HostId::new("bbc-live").unwrap();
    let scratch = tempfile::tempdir().unwrap();

    let perms = IdentityId("perms".into());
    let perms_secret = SecretRef::File(token_file(TOKEN_FILE));
    let mut ids = BTreeMap::from([(
        perms.clone(),
        BbcIdentity {
            secret: perms_secret.clone(),
            cred: BbcCred::ApiToken,
            roles: [BbcRole::Perms].into(),
            account_uuid: None,
        },
    )]);
    assert!(
        std::env::var_os(INVENTORY_TOKEN_FILE).is_some()
            || std::env::var_os(INVENTORY_KIND).is_none(),
        "{INVENTORY_KIND} is set without {INVENTORY_TOKEN_FILE}"
    );
    let inv_cred = std::env::var_os(INVENTORY_TOKEN_FILE).map(|_| {
        let cred = match std::env::var(INVENTORY_KIND).as_deref() {
            Ok("api") | Err(_) => BbcCred::ApiToken,
            Ok("access") => BbcCred::AccessToken,
            Ok(k) => panic!("{INVENTORY_KIND} must be api or access, not {k:?}"),
        };
        let secret = SecretRef::File(token_file(INVENTORY_TOKEN_FILE));
        ids.insert(
            IdentityId("inventory".into()),
            BbcIdentity {
                secret: secret.clone(),
                cred,
                roles: [BbcRole::Inventory].into(),
                account_uuid: None,
            },
        );
        (secret, cred)
    });
    let mut users = Vec::new();
    let mut b3_not_run = Vec::new();
    for (label, file, uuid, expect_empty) in [
        ("user", USER_TOKEN_FILE, USER_UUID, false),
        ("no-access user", NOACCESS_TOKEN_FILE, NOACCESS_UUID, true),
    ] {
        let has_file = std::env::var_os(file).is_some();
        let u = std::env::var(uuid);
        assert_eq!(
            has_file,
            u.is_ok(),
            "set both {file} and {uuid}, or neither"
        );
        if let Ok(u) = u {
            let iid = IdentityId(format!("user-{}", users.len()));
            ids.insert(
                iid.clone(),
                BbcIdentity {
                    secret: SecretRef::File(token_file(file)),
                    cred: BbcCred::OAuth(OAuthGrant::AuthorizationCode),
                    roles: [BbcRole::User].into(),
                    account_uuid: Some(u.clone()),
                },
            );
            users.push(User {
                label,
                identity: iid,
                uuid: norm_uuid(&u).unwrap_or_else(|| panic!("{uuid}: not an account uuid")),
                expect_empty,
            });
        } else {
            b3_not_run.push(format!("{label}: not run: set {file} and {uuid}"));
        }
    }

    let transport = UreqTransport::new(&origin, Duration::from_secs(30), 16 << 20).unwrap();
    let meter = Arc::new(Meter::new(Arc::new(transport)));
    let cfg = BbcConfig {
        workspaces: vec![ws.clone()],
        git_base,
        ..BbcConfig::default()
    };
    let host = BbcHost::new(host_id.clone(), meter.clone(), ids, cfg.clone()).expect("host config");
    let inv = host.identity_for(BbcRole::Inventory).unwrap();

    let admin = std::env::var_os(ADMIN_TOKEN_FILE).map(|_| {
        let secret = SecretRef::File(token_file(ADMIN_TOKEN_FILE));
        let iid = IdentityId("admin".into());
        let ids = BTreeMap::from([(
            iid.clone(),
            BbcIdentity {
                secret: secret.clone(),
                cred: BbcCred::ApiToken,
                roles: [BbcRole::Perms, BbcRole::Inventory].into(),
                account_uuid: None,
            },
        )]);
        let ahost =
            BbcHost::new(host_id.clone(), meter.clone(), ids, cfg.clone()).expect("admin host");
        Admin {
            host: ahost,
            id: Identity {
                id: iid,
                host: host_id.clone(),
            },
            secret,
        }
    });
    let git = std::env::var(GIT_REPO).ok().map(|slug| GitPlan {
        slug,
        scratch: scratch.path().to_path_buf(),
    });

    let ctx = Ctx {
        host: &host,
        meter: &meter,
        host_id: host_id.clone(),
        perms: Identity {
            id: perms,
            host: host_id,
        },
        perms_secret,
        inv,
        inv_cred,
        admin,
        users,
        b3_not_run,
        git,
    };
    let started = std::time::Instant::now();
    let mut r = Report::default();
    run_contract(&ctx, &mut r);
    r.info("TIME", format!("{:.1} s", started.elapsed().as_secs_f64()));
    eprintln!("SUMMARY {}", r.summary());
    assert_eq!(r.count(Status::Fail), 0, "live contract: {}", r.summary());
}

// ---------------------------------------------------------------------------
// Offline: the same contract against the recorded fixture

mod offline {
    use super::*;
    use lanternfish_scm::http::{Method, ReplayKey, ReplayTransport};
    use lanternfish_scm::model::HostRepoId;

    const ORIGIN: &str = "https://api.bbc.example.test";

    fn stand() -> serde_json::Value {
        serde_json::from_str(include_str!("fixtures/bbcloud/stand.json")).unwrap()
    }

    fn uuid_of(kind: &str, name: &str) -> String {
        stand()[kind][name].as_str().unwrap().to_string()
    }

    fn enc(u: &str) -> String {
        u.replace('{', "%7B").replace('}', "%7D")
    }

    fn key(label: &str, path: &str) -> ReplayKey {
        ReplayKey {
            method: Method::Get,
            path_and_query: path.into(),
            sudo: Some(label.into()),
        }
    }

    /// `stand.json` as a strict replay, plus an `admin` label (synthetic):
    /// the fixture's owner account (`/2.0/user` of `hooks`), admin on both
    /// workspaces (`/2.0/user/workspaces` and the permission probe of
    /// `perms`), reading every repo (the inventory's listing).
    fn replay() -> ReplayTransport {
        let v = stand();
        assert_eq!(v["origin"], ORIGIN);
        let mut t = ReplayTransport::new(ORIGIN);
        for e in v["exchanges"].as_array().unwrap() {
            let headers: Vec<(String, String)> = e["headers"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.to_ascii_lowercase(), v.as_str().unwrap().to_string()))
                .collect();
            let method = match e["method"].as_str().unwrap() {
                "GET" => Method::Get,
                "POST" => Method::Post,
                m => panic!("method {m}"),
            };
            let path = e["path"].as_str().unwrap().to_string();
            let sudo = e["sudo"].as_str().unwrap().to_string();
            let resp = Response {
                status: e["status"].as_u64().unwrap() as u16,
                headers,
                body: serde_json::to_vec(&e["body"]).unwrap(),
            };
            let as_admin = (sudo == "inv"
                && (path.starts_with("/2.0/workspaces/")
                    || path.starts_with("/2.0/repositories/"))
                && !path.contains("/pullrequests"))
                || (sudo == "hooks" && path == "/2.0/user")
                || (sudo == "perms"
                    && (path.starts_with("/2.0/user/workspaces")
                        || path.ends_with("/permissions/repositories?pagelen=1&page=1")));
            if as_admin {
                t.add(key("admin", &path), resp.clone());
            }
            // The B5 size probe asks the validation page again, sorted
            // (synthetic: the fixture records only the unsorted one).
            if sudo == "perms" && path.ends_with("/permissions/repositories?pagelen=1&page=1") {
                let sorted = path.replace("?pagelen=1&", "?pagelen=1&sort=repository.created_on&");
                t.add(key("perms", &sorted), resp.clone());
            }
            t.add(
                ReplayKey {
                    method,
                    path_and_query: path,
                    sudo: Some(sudo),
                },
                resp,
            );
        }
        for l in ["inv", "perms", "alice", "bob", "admin"] {
            t.label_auth(&format!("Bearer {l}-token"), l);
        }
        t
    }

    fn secret(dir: &std::path::Path, label: &str) -> SecretRef {
        let p = dir.join(label);
        std::fs::write(&p, format!("{label}-token\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        SecretRef::File(p)
    }

    /// The contract over `t`, configured as the fixture's stand: a
    /// workspace-access-token inventory, an API-token perms identity, the
    /// owner account as the extra admin (see [`replay`]), and alice and bob
    /// as delegated users, labelled `user-a` and `user-b`.
    fn run(t: ReplayTransport) -> (Report, Arc<ReplayTransport>) {
        let dir = tempfile::tempdir().unwrap();
        let replay = Arc::new(t);
        let meter = Arc::new(Meter::new(replay.clone()));
        let host_id = HostId::new("bbc").unwrap();
        let cfg = BbcConfig {
            workspaces: vec!["acme".into(), "beta".into()],
            git_base: "https://bbc.example.test".into(),
            page_len: 2,
            pr_page_len: 2,
            max_pages: 20,
            ..BbcConfig::default()
        };
        let perms_secret = secret(dir.path(), "perms");
        let inv_secret = secret(dir.path(), "inv");
        let mut ids = BTreeMap::new();
        ids.insert(
            IdentityId("perms".into()),
            BbcIdentity {
                secret: perms_secret.clone(),
                cred: BbcCred::ApiToken,
                roles: [BbcRole::Perms].into(),
                account_uuid: None,
            },
        );
        ids.insert(
            IdentityId("inv".into()),
            BbcIdentity {
                secret: inv_secret.clone(),
                cred: BbcCred::AccessToken,
                roles: [BbcRole::Inventory].into(),
                account_uuid: None,
            },
        );
        let mut users = Vec::new();
        for (name, label) in [("alice", "user-a"), ("bob", "user-b")] {
            let iid = IdentityId(format!("user-{name}"));
            ids.insert(
                iid.clone(),
                BbcIdentity {
                    secret: secret(dir.path(), name),
                    cred: BbcCred::OAuth(OAuthGrant::AuthorizationCode),
                    roles: [BbcRole::User].into(),
                    account_uuid: Some(uuid_of("accounts", name)),
                },
            );
            users.push(User {
                label,
                identity: iid,
                uuid: uuid_of("accounts", name),
                expect_empty: false,
            });
        }
        let host = BbcHost::new(host_id.clone(), meter.clone(), ids, cfg.clone()).unwrap();
        let admin_secret = secret(dir.path(), "admin");
        let aid = IdentityId("admin".into());
        let ahost = BbcHost::new(
            host_id.clone(),
            meter.clone(),
            BTreeMap::from([(
                aid.clone(),
                BbcIdentity {
                    secret: admin_secret.clone(),
                    cred: BbcCred::ApiToken,
                    roles: [BbcRole::Perms, BbcRole::Inventory].into(),
                    account_uuid: None,
                },
            )]),
            cfg,
        )
        .unwrap();
        let ident = |l: &str| Identity {
            id: IdentityId(l.into()),
            host: host_id.clone(),
        };
        let ctx = Ctx {
            host: &host,
            meter: &meter,
            host_id: host_id.clone(),
            perms: ident("perms"),
            perms_secret,
            inv: ident("inv"),
            inv_cred: Some((inv_secret, BbcCred::AccessToken)),
            admin: Some(Admin {
                host: ahost,
                id: ident("admin"),
                secret: admin_secret,
            }),
            users,
            b3_not_run: vec![],
            git: None,
        };
        let mut r = Report::default();
        run_contract(&ctx, &mut r);
        (r, replay)
    }

    fn lines(r: &Report) -> Vec<String> {
        r.findings.iter().map(Finding::line).collect()
    }

    fn assert_line(all: &[String], prefix: &str) {
        assert!(
            all.iter().any(|l| l.starts_with(prefix)),
            "missing {prefix:?}:\n{}",
            all.join("\n")
        );
    }

    /// R73 stage 2: since R77 a refused ls-remote leaves the advertiser as
    /// the fixed `GitFailure::Auth` text, not git's stderr, so the
    /// no-credential check must accept that text as an authentication
    /// refusal (stage 2 printed a false FAIL on it).
    #[test]
    fn offline_auth_refusal_accepts_the_fixed_git_text() {
        use lanternfish_scm::gitx::GitFailure;
        let e = format!(
            "Transient: transient: git ls-remote failed (exit 128): {}",
            GitFailure::Auth.as_str()
        );
        assert!(auth_refusal(&e), "{e}");
        for v in [
            GitFailure::MissingRemoteRef,
            GitFailure::Network,
            GitFailure::Timeout,
            GitFailure::Local,
            GitFailure::Protocol,
            GitFailure::Other,
        ] {
            assert!(!auth_refusal(v.as_str()), "{v:?}");
        }
    }

    /// The whole contract over the fixture: every request matched a
    /// recorded exchange, tokens travel only as Bearer, no line names a
    /// token, repo or user, and the report answers each item.
    #[test]
    fn offline_contract_against_the_fixture() {
        let (r, t) = run(replay());
        assert!(t.misses().is_empty(), "unmatched: {:?}", t.misses());
        for req in t.log() {
            let auth = req.header("Authorization").expect("authorized").expose();
            assert!(auth.starts_with("Bearer "), "REST is Bearer only");
        }
        // Read-only: every request is a GET.
        assert!(t.log().iter().all(|q| q.method == Method::Get));
        let all = lines(&r);
        let text = all.join("\n");
        assert_nothing_named(&all);
        for want in [
            "PASS CRED perms (workspace admin API token) credential accepted",
            "PASS CRED inventory (AccessToken) credential accepted",
            "PASS INV inventory and perms tokens differ (compared, not printed)",
            "INFO INV the inventory is an access token: it has no account to compare",
            "PASS INV the adapter meters the two identities in separate REST buckets (2 rest buckets)",
            "PASS LIST inventory identity listed",
            "PASS B5 workspace #0: permission sweep with sort=repository.created_on accepted",
            "PASS B5 workspace #1: permission sweep with sort=repository.created_on accepted",
            // The fixture's pagelen=1 page records no `size`.
            "INFO B5 the sorted permission page returns no size",
            "INFO B5 accepted is not honoured",
            "PASS REPO per-repo and bulk effective permissions agree",
            "PASS LOC confirm_git_location accepts a repo's own clone URL",
            "PASS LOC confirm_git_location refuses another repo's clone URL (Transient)",
            "INFO GIT not run",
            "INFO B1 perms account:",
            "INFO RL the adapter learned no X-RateLimit-Limit",
            "INFO RL no X-RateLimit-* or Retry-After header on any of",
            "INFO COST total:",
        ] {
            assert_line(&all, want);
        }
        // The fixture's verdicts, pinned: the owner (admin on both
        // workspaces, no row in the effective answer) is under-granted;
        // user-a's listing agrees; user-b's is narrower (deny evidence).
        let verdicts: Vec<&String> = all
            .iter()
            .filter(|l| (l.contains(" B1 ") || l.contains(" B3 ")) && !l.starts_with("INFO "))
            .collect();
        assert_eq!(
            verdicts,
            [
                "PASS B1 the B1 account is a workspace admin, distinct from perms (credential checked)",
                "FAIL B1 admin with no repo grant: reads 3 private repos, effective rows grant 0; read but not granted 3, granted but not read 0: effective rows omit admin reads (under-grant; false negatives until user-centric sync covers them)",
                "PASS B3 user-a: user listing 2 private repos, effective endpoint grants 2; only listed 0, only granted 0: listing and effective grants agree",
                "FAIL B3 user-b: user listing 0 private repos, effective endpoint grants 1; only listed 0, only granted 1: grants the user's own listing lacks; with user_listing_denies on they become deny evidence (suspended)",
            ],
            "{text}"
        );
        // The meter saw exactly the requests the replay logged.
        assert_line(
            &all,
            &format!("INFO COST total: {} REST calls", t.log().len()),
        );
    }

    /// A refused sort parameter is a B5 FAIL; B1 and B3 then say they did
    /// not run instead of comparing against nothing.
    #[test]
    fn offline_refused_sort_is_a_b5_fail() {
        let mut t = replay();
        let ws = enc(&uuid_of("workspaces", "acme"));
        t.add(
            key(
                "perms",
                &format!(
                    "/2.0/workspaces/{ws}/permissions/repositories?pagelen=2&sort=repository.created_on&page=1"
                ),
            ),
            Response {
                status: 400,
                headers: vec![],
                body: br#"{"type":"error","error":{"message":"Invalid field name: repository.created_on"}}"#
                    .to_vec(),
            },
        );
        let (r, _) = run(t);
        let all = lines(&r);
        assert_line(
            &all,
            "FAIL B5 workspace #0: permission sweep with sort=repository.created_on refused",
        );
        assert_line(&all, "INFO B1 not run: the sweep failed");
        assert_line(&all, "INFO B3 user-a: not run: the sweep failed");
        assert!(
            !all.iter().any(|l| l.starts_with("INFO B5 accepted")),
            "{}",
            all.join("\n")
        );
    }

    /// Rate-limit headers reach the report twice: as the adapter learned
    /// them (per bucket) and as sent (every `x-ratelimit-*` value).
    #[test]
    fn offline_rate_limit_headers_are_reported() {
        let mut t = replay();
        let ws = uuid_of("workspaces", "acme");
        let path = format!(
            "/2.0/repositories/{}?pagelen=2&sort=created_on&page=1",
            enc(&ws)
        );
        let body = stand()["exchanges"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["path"] == path.as_str() && e["sudo"] == "inv")
            .map(|e| serde_json::to_vec(&e["body"]).unwrap())
            .unwrap();
        t.add(
            key("inv", &path),
            Response {
                status: 200,
                headers: vec![
                    ("x-ratelimit-limit".into(), "500".into()),
                    ("x-ratelimit-nearlimit".into(), "true".into()),
                    ("x-ratelimit-resource".into(), "api".into()),
                ],
                body,
            },
        );
        let (r, _) = run(t);
        let all = lines(&r);
        // Page 1 is answered twice: read, then re-read after page 2 (R111, A6).
        for want in [
            "INFO RL bucket rest:inv: X-RateLimit-Limit 500; NearLimit seen true; 2 responses",
            "INFO RL x-ratelimit-limit: 500 (2 of",
            "INFO RL x-ratelimit-nearlimit: true (2 of",
            "INFO RL x-ratelimit-resource: api (2 of",
        ] {
            assert_line(&all, want);
        }
    }

    fn names_in(line: &str) -> BTreeSet<String> {
        line.split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
            .map(String::from)
            .collect()
    }

    /// No line names a token, workspace slug, repo, account or uuid.
    fn assert_nothing_named(all: &[String]) {
        let text = all.join("\n");
        let mut words: BTreeSet<String> = ["acme", "beta"].into_iter().map(String::from).collect();
        let mut uuids = Vec::new();
        for kind in ["repos", "accounts", "workspaces"] {
            for (name, uuid) in stand()[kind].as_object().unwrap() {
                // `sync` and `owner` are also prose words ("user-centric
                // sync"); their uuids are still checked.
                if !["sync", "owner"].contains(&name.as_str()) {
                    words.insert(name.clone());
                }
                let u = uuid
                    .as_str()
                    .unwrap()
                    .trim_matches(|c| c == '{' || c == '}');
                uuids.push(u.to_string());
            }
        }
        for l in all {
            assert!(!l.contains("-token"), "token file content printed:\n{text}");
            let found = names_in(l);
            for w in &words {
                assert!(!found.contains(w), "{w:?} printed:\n{text}");
            }
            for u in &uuids {
                assert!(!l.contains(u.as_str()), "{u:?} printed:\n{text}");
            }
        }
    }

    /// M1: an account that is not a workspace admin cannot answer B1: the
    /// run says so and prints no B1 verdict (and names no workspace).
    #[test]
    fn offline_b1_account_must_be_a_workspace_admin() {
        let mut t = replay();
        let path = "/2.0/user/workspaces?pagelen=100&page=1";
        let mut body = stand()["exchanges"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["path"] == path && e["sudo"] == "perms")
            .unwrap()["body"]
            .clone();
        for v in body["values"].as_array_mut().unwrap() {
            v["administrator"] = false.into();
        }
        t.add(
            key("admin", path),
            Response {
                status: 200,
                headers: vec![],
                body: serde_json::to_vec(&body).unwrap(),
            },
        );
        let (r, _) = run(t);
        let all = lines(&r);
        assert_line(&all, "FAIL B1 the B1 account is not a workspace admin");
        assert!(
            !all.iter()
                .any(|l| l.contains("B1 admin with no repo grant")),
            "{}",
            all.join("\n")
        );
        assert_nothing_named(&all);
    }

    /// M1: an incomplete user listing is not a B3 PASS.
    #[test]
    fn offline_incomplete_user_listing_is_a_b3_fail() {
        let mut t = replay();
        let ws = enc(&uuid_of("workspaces", "beta"));
        t.add(
            key(
                "alice",
                &format!(
                    "/2.0/repositories/{ws}?q=is_private%3Dtrue&pagelen=2&sort=created_on&page=1"
                ),
            ),
            Response {
                status: 403,
                headers: vec![],
                body: br#"{"type":"error","error":{"message":"Forbidden"}}"#.to_vec(),
            },
        );
        let (r, _) = run(t);
        let all = lines(&r);
        assert_line(&all, "FAIL B3 user-a: user listing incomplete");
        assert!(
            !all.iter().any(|l| l.starts_with("PASS B3 user-a")),
            "{}",
            all.join("\n")
        );
    }

    /// M1: comparing two empty sets answers nothing: not a PASS.
    #[test]
    fn offline_empty_comparisons_are_not_a_pass() {
        let empty = BTreeSet::new();
        assert_ne!(b1_finding("x", &empty, &empty).status, Status::Pass);
        assert_ne!(b3_finding("u", &empty, &empty, false).status, Status::Pass);
        // A no-access user is expected empty on both sides.
        assert_eq!(b3_finding("n", &empty, &empty, true).status, Status::Pass);
    }

    fn keys(n: &[&str]) -> BTreeSet<RepoKey> {
        let h = HostId::new("bbc").unwrap();
        n.iter()
            .map(|s| RepoKey::new(h.clone(), HostRepoId::new(*s).unwrap()))
            .collect()
    }

    #[test]
    fn offline_b1_and_b3_verdicts() {
        let (a, ab, abc) = (keys(&["a"]), keys(&["a", "b"]), keys(&["a", "b", "c"]));
        assert_eq!(b1_finding("x", &ab, &ab).status, Status::Pass);
        let under = b1_finding("x", &abc, &a);
        assert_eq!(under.status, Status::Fail);
        assert!(
            under.text.contains("read but not granted 2") && under.text.contains("under-grant")
        );
        let over = b1_finding("x", &a, &ab);
        assert_eq!(over.status, Status::Fail);
        assert!(over.text.contains("over-grant"));

        assert_eq!(b3_finding("u", &ab, &ab, false).status, Status::Pass);
        let narrow = b3_finding("u", &a, &ab, false);
        assert_eq!(narrow.status, Status::Fail);
        assert!(narrow.text.contains("only granted 1") && narrow.text.contains("deny evidence"));
        let wide = b3_finding("u", &ab, &a, false);
        assert!(wide.status == Status::Fail && wide.text.contains("under-grant"));
        let empty = BTreeSet::new();
        assert_eq!(b3_finding("n", &empty, &empty, true).status, Status::Pass);
        assert_eq!(b3_finding("n", &empty, &a, true).status, Status::Fail);
        assert_eq!(b3_finding("n", &a, &a, true).status, Status::Fail);
    }

    #[test]
    fn offline_size_verdicts() {
        assert_eq!(
            size_finding(200, br#"{"size":3,"values":[]}"#).status,
            Status::Pass
        );
        assert_eq!(size_finding(200, br#"{"values":[]}"#).status, Status::Info);
        assert_eq!(size_finding(400, b"{}").status, Status::Fail);
    }

    /// L1: uuids and quoted names leave no trace in a printed line.
    #[test]
    fn offline_scrub_redacts_uuids_and_quoted_names() {
        let t = r#"token belongs to {e0000000-0000-4000-8000-000000000001}, not the configured {x}; the account cannot see workspace "acme"; GET /2.0/repositories/%7Ba0%7D/%7Bd0%7D: status 599"#;
        assert_eq!(
            scrub(t),
            "token belongs to <uuid>, not the configured <uuid>; the account cannot see workspace <redacted> GET /2.0/repositories/<uuid>/<uuid>: status 599"
        );
    }

    /// L5: only an authentication refusal counts as "refused".
    #[test]
    fn offline_anonymous_git_needs_an_auth_refusal() {
        for refused in [
            "fatal: could not read Username for 'https://bitbucket.org': terminal prompts disabled",
            "remote: Repository not found.",
            "fatal: unable to access 'https://bitbucket.org/w/r.git/': The requested URL returned error: 401",
            "fatal: Authentication failed for 'https://bitbucket.org/w/r.git/'",
        ] {
            assert!(auth_refusal(refused), "{refused}");
        }
        for other in [
            "fatal: unable to access 'https://bitbucket.org/w/r.git/': Could not resolve host: bitbucket.org",
            "ls-remote timed out after 120s",
            "The requested URL returned error: 502",
        ] {
            assert!(!auth_refusal(other), "{other}");
        }
    }

    #[test]
    fn offline_rate_limit_header_filter() {
        let h = vec![
            ("X-RateLimit-Limit".to_string(), " 1000 ".to_string()),
            ("x-ratelimit-nearlimit".to_string(), "false".to_string()),
            ("Retry-After".to_string(), "30".to_string()),
            ("content-type".to_string(), "application/json".to_string()),
        ];
        assert_eq!(
            rate_limit_headers(&h),
            vec![
                ("x-ratelimit-limit".to_string(), "1000".to_string()),
                ("x-ratelimit-nearlimit".to_string(), "false".to_string()),
                ("retry-after".to_string(), "30".to_string()),
            ]
        );
    }
}
