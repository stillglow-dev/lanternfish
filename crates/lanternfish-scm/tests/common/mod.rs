//! Shared by the fixture tests and the opt-in live stand tests: one
//! assertion per adapter that its snapshots reproduce `expected.tsv`.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Wake, Waker};

use lanternfish_scm::host::{CodeHost, Identity, UserCredHandle};
use lanternfish_scm::hosts::bbdc::BbdcHost;
use lanternfish_scm::hosts::gitea::GiteaHost;
use lanternfish_scm::hosts::github::GitHubHost;
use lanternfish_scm::model::{
    HostAccount, HostGroup, IdentityId, LossReason, RepoKey, RepoMeta, Subject,
};
use lanternfish_scm::readers::{ANONYMOUS, ExpectedRow, Universe, repo_readers};

pub const USERS: [&str; 6] = ["alice", "bob", "carol", "dave", "erin", "frank"];

struct Unpark(std::thread::Thread);
impl Wake for Unpark {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Whether an origin is loopback (live stand tests refuse anything else).
pub fn loopback(origin: &str) -> bool {
    let auth = origin.split_once("://").map_or("", |(_, a)| a);
    let host = match auth.rsplit_once(':') {
        Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) => h,
        _ => auth,
    };
    matches!(host, "127.0.0.1" | "localhost" | "[::1]")
}

/// Minimal executor: the adapter's futures complete on the calling thread.
pub fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = std::pin::pin!(f);
    let waker = Waker::from(Arc::new(Unpark(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        std::thread::park();
    }
}

pub fn all_repos(h: &dyn CodeHost, id: &Identity) -> Vec<RepoMeta> {
    let mut out = Vec::new();
    let mut page = None;
    loop {
        let p = block_on(h.list_repos(id, page)).expect("list_repos");
        out.extend(p.items);
        match p.next {
            Some(n) => page = Some(n),
            None => return out,
        }
    }
}

fn short_name(m: &RepoMeta) -> String {
    m.repo_id.rsplit('/').next().unwrap().to_string()
}

/// Every mismatch between the host and the ground truth, as text.
pub fn matrix_mismatches(h: &GiteaHost, id: &Identity, expected: &[ExpectedRow]) -> Vec<String> {
    let mut bad = Vec::new();
    let repos = all_repos(h, id);
    let by_name: BTreeMap<String, RepoMeta> =
        repos.iter().map(|m| (short_name(m), m.clone())).collect();
    let universe = Universe {
        accounts: USERS.iter().map(|s| s.to_string()).collect(),
        // Restricted accounts are outside `NonRestricted` (none on the stand).
        restricted: block_on(h.site_accounts(&id.id))
            .expect("site_accounts")
            .restricted,
    };
    let principals: BTreeSet<String> = USERS
        .iter()
        .map(|s| s.to_string())
        .chain([ANONYMOUS.to_string()])
        .collect();
    let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut readers: BTreeMap<RepoKey, BTreeSet<String>> = BTreeMap::new();
    for m in &repos {
        let snap = block_on(h.sync_perms_repo(id, &m.key.repo)).expect("sync_perms_repo");
        if !snap.complete {
            bad.push(format!(
                "{}: snapshot incomplete {:?}",
                m.repo_id, snap.lossy
            ));
        }
        for g in &snap.grants {
            if let Subject::Group(gid) = &g.subject
                && !groups.contains_key(gid)
            {
                let hg = HostGroup {
                    host: h.id().clone(),
                    group: gid.clone(),
                };
                let gs = block_on(h.expand_group(id, &hg)).expect("expand_group");
                groups.insert(gid.clone(), gs.members.into_iter().collect());
            }
        }
        let r: BTreeSet<String> = repo_readers(&snap, &groups, &universe)
            .intersection(&principals)
            .cloned()
            .collect();
        readers.insert(m.key.clone(), r);
    }
    let mut refs_cache: BTreeMap<RepoKey, BTreeSet<String>> = BTreeMap::new();
    for row in expected.iter().filter(|r| r.applies_to("gitea")) {
        let Some(m) = by_name.get(&row.repo) else {
            bad.push(format!("{}: repo not listed", row.repo));
            continue;
        };
        if row.r#ref != "*" {
            let refs = refs_cache.entry(m.key.clone()).or_insert_with(|| {
                block_on(h.list_refs_rest(id, &m.key.repo))
                    .expect("list_refs_rest")
                    .into_iter()
                    .map(|(r, _)| r)
                    .collect()
            });
            if !refs.contains(&row.r#ref) {
                bad.push(format!("{} {}: ref not on host", row.repo, row.r#ref));
            }
        }
        // Gitea is repo-granular (D18): every ref has the repo's readers.
        let got = &readers[&m.key];
        if got != &row.readers {
            bad.push(format!(
                "{} {}: readers {:?}, expected {:?}",
                row.repo, row.r#ref, got, row.readers
            ));
        }
    }
    // The other direction: each user's sudo view must agree.
    for u in USERS {
        let handle = UserCredHandle {
            identity: id.id.clone(),
            account: HostAccount {
                host: h.id().clone(),
                account: u.to_string(),
            },
        };
        let snap = block_on(h.sync_perms_user(&handle)).expect("sync_perms_user");
        let got: BTreeSet<RepoKey> = snap.grants.iter().map(|g| g.unit.repo().clone()).collect();
        let want: BTreeSet<RepoKey> = readers
            .iter()
            .filter(|(_, r)| r.contains(u))
            .map(|(k, _)| k.clone())
            .collect();
        if got != want {
            bad.push(format!(
                "sudo {u}: repos {got:?}, repo-centric says {want:?}"
            ));
        }
    }
    bad
}

/// The BBDC version of [`matrix_mismatches`].
///
/// - Grants name numeric user ids; they are mapped to names through the
///   site account listing before comparing with `expected.tsv`.
/// - `AllAuthenticated` reaches only the licensed, active accounts.
/// - Every snapshot is lossy while a global admin exists (§18.4); a loss
///   reason outside `allowed_loss` is a mismatch.
/// - `users` maps a user name to its delegated-token identity. For each,
///   the host-evaluated listing must cover every repo the repo-centric
///   union grants that user (anything else would be a leak), and may exceed
///   it only on repos whose snapshot disclosed a loss besides the global
///   admin one.
pub fn bbdc_matrix_mismatches(
    h: &BbdcHost,
    id: &Identity,
    expected: &[ExpectedRow],
    allowed_loss: &[&str],
    users: &BTreeMap<String, IdentityId>,
) -> Vec<String> {
    let mut bad = Vec::new();
    let repos = all_repos(h, id);
    let by_name: BTreeMap<String, RepoMeta> =
        repos.iter().map(|m| (short_name(m), m.clone())).collect();
    let site = block_on(h.site_accounts(&id.id)).expect("site_accounts");
    let name = |a: &str| -> String {
        a.parse::<i64>()
            .ok()
            .and_then(|n| site.name_of(n))
            .map_or_else(|| format!("?{a}"), str::to_string)
    };
    let universe = Universe {
        accounts: site.licensed_active.iter().map(|n| n.to_string()).collect(),
        restricted: BTreeSet::new(),
    };
    let principals: BTreeSet<String> = USERS
        .iter()
        .map(|s| s.to_string())
        .chain([ANONYMOUS.to_string()])
        .collect();
    let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut readers: BTreeMap<RepoKey, BTreeSet<String>> = BTreeMap::new();
    let mut extra_loss: BTreeSet<RepoKey> = BTreeSet::new();
    let global = LossReason::Other(lanternfish_scm::hosts::bbdc::loss::GLOBAL_IMPLIED.into());
    for m in &repos {
        let snap = block_on(h.sync_perms_repo(id, &m.key.repo)).expect("sync_perms_repo");
        for l in &snap.lossy {
            let ok = matches!(l, LossReason::Other(s) if allowed_loss.contains(&s.as_str()));
            if !ok {
                bad.push(format!("{}: unexpected loss {l:?}", m.repo_id));
            }
            if l != &global {
                extra_loss.insert(m.key.clone());
            }
        }
        if snap.complete != snap.lossy.is_empty() {
            bad.push(format!("{}: complete flag disagrees with lossy", m.repo_id));
        }
        for g in &snap.grants {
            if let Subject::Group(gid) = &g.subject
                && !groups.contains_key(gid)
            {
                let hg = HostGroup {
                    host: h.id().clone(),
                    group: gid.clone(),
                };
                let gs = block_on(h.expand_group(id, &hg)).expect("expand_group");
                groups.insert(gid.clone(), gs.members.into_iter().collect());
            }
        }
        let r: BTreeSet<String> = repo_readers(&snap, &groups, &universe)
            .iter()
            .map(|a| if a == ANONYMOUS { a.clone() } else { name(a) })
            .filter(|a| principals.contains(a))
            .collect();
        readers.insert(m.key.clone(), r);
    }
    for row in expected.iter().filter(|r| r.applies_to("bitbucket")) {
        let Some(m) = by_name.get(&row.repo) else {
            bad.push(format!("{}: repo not listed", row.repo));
            continue;
        };
        if row.r#ref != "*" {
            continue;
        }
        let got = &readers[&m.key];
        if got != &row.readers {
            bad.push(format!(
                "{}: readers {:?}, expected {:?}",
                row.repo, got, row.readers
            ));
        }
    }
    for (u, iid) in users {
        let Some(acct) = site
            .users
            .iter()
            .find(|(_, (n, _, _))| n == u)
            .map(|(k, _)| k.to_string())
        else {
            bad.push(format!("user {u}: not in the site listing"));
            continue;
        };
        let handle = UserCredHandle {
            identity: iid.clone(),
            account: HostAccount {
                host: h.id().clone(),
                account: acct,
            },
        };
        let snap = block_on(h.sync_perms_user(&handle)).expect("sync_perms_user");
        let got: BTreeSet<RepoKey> = snap.grants.iter().map(|g| g.unit.repo().clone()).collect();
        let want: BTreeSet<RepoKey> = readers
            .iter()
            .filter(|(_, r)| r.contains(u))
            .map(|(k, _)| k.clone())
            .collect();
        for k in want.difference(&got) {
            bad.push(format!(
                "user {u}: repo-centric grants {} but the host does not list it (leak)",
                k.encode()
            ));
        }
        for k in got.difference(&want) {
            if !extra_loss.contains(k) {
                bad.push(format!(
                    "user {u}: host lists {} but repo-centric misses it without disclosure",
                    k.encode()
                ));
            }
        }
    }
    bad
}

/// What [`gerrit_matrix`] derived, for further assertions.
#[derive(Debug, Default)]
pub struct GerritMatrix {
    /// Problems against the ground truth, as text.
    pub bad: Vec<String>,
    /// Project → (ref → readers among `USERS`), for every indexed ref.
    pub readers: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
    /// Project → repo-scope (structure) snapshot.
    pub repo_snaps: BTreeMap<String, lanternfish_scm::model::PermSnapshot>,
    /// User → user-scope snapshot.
    pub user_snaps: BTreeMap<String, lanternfish_scm::model::PermSnapshot>,
}

/// A store for a Gerrit host with every listed project, for resolving
/// refs the way `PermView` will (through `ref_class` / `acl_mode`).
pub const GERRIT_ORIGIN: &str = "http://gerrit.example.test:8080";

pub fn gerrit_store(
    dir: &std::path::Path,
    h: &lanternfish_scm::hosts::gerrit::GerritHost,
    id: &Identity,
) -> lanternfish_scm::store::Store {
    use lanternfish_scm::store::{HostRecord, Store, default_path};
    let mut s = Store::open(&default_path(dir)).unwrap();
    s.upsert_host(
        &HostRecord {
            id: h.id().clone(),
            base_url: GERRIT_ORIGIN.into(),
            caps: lanternfish_scm::caps::HostCaps::defaults(
                lanternfish_scm::caps::HostKind::Gerrit,
            ),
            guard_mode: lanternfish_scm::guard::GuardMode::FailClosed,
        },
        lanternfish_scm::model::UnixMillis(1),
    )
    .unwrap();
    for m in all_repos(h, id) {
        s.upsert_repo(&m, lanternfish_scm::model::UnixMillis(2))
            .unwrap();
        gerrit_seed_tips(&mut s, h, &m.key);
    }
    s
}

/// Commit the host's indexed tips for `key` to the store, as a bootstrap
/// reconcile would, before any structure is derived: tag classes are
/// written only while the tips they were derived from are the stored ones.
pub fn gerrit_seed_tips(
    s: &mut lanternfish_scm::store::Store,
    h: &lanternfish_scm::hosts::gerrit::GerritHost,
    key: &RepoKey,
) {
    use lanternfish_scm::store::{RefBatch, TipUpdate};
    let Some(tips) = h.indexed_refs(key).unwrap() else {
        return;
    };
    let batch = RefBatch {
        cause: lanternfish_scm::model::ChangeCause::Bootstrap,
        observed_at: lanternfish_scm::model::UnixMillis(3),
        mirror: std::path::PathBuf::from("/nonexistent/mirror.git"),
        updates: tips
            .into_iter()
            .map(|t| TipUpdate {
                name: t.name.clone(),
                expected_old: None,
                new: Some(t),
                reason: None,
            })
            .collect(),
    };
    s.commit_ref_changes(key, &batch).unwrap();
}

/// A guard assessment that is not suspect.
pub fn ok_assessment() -> lanternfish_scm::guard::Assessment {
    use lanternfish_scm::guard::{GuardConfig, SweepObservation, assess};
    assess(
        &GuardConfig::default(),
        &SweepObservation {
            covered: 10,
            ..Default::default()
        },
    )
}

/// `sync_perms_repo` then `apply_structure` (not suspect).
pub fn gerrit_derive_repo(
    h: &lanternfish_scm::hosts::gerrit::GerritHost,
    id: &Identity,
    store: &mut lanternfish_scm::store::Store,
    repo: &str,
    now: lanternfish_scm::model::UnixMillis,
) -> Result<lanternfish_scm::model::PermSnapshot, lanternfish_scm::error::HostError> {
    let r = lanternfish_scm::model::HostRepoId::new(repo).unwrap();
    let mut result = block_on(h.sync_perms_repo(id, &r));
    let obsolete = h.invalidated_layouts();
    if !obsolete.is_empty() {
        let keys: Vec<_> = obsolete
            .iter()
            .map(|repo| lanternfish_scm::model::RepoKey::new(h.id().clone(), repo.clone()))
            .collect();
        store.invalidate_gerrit_layouts(&keys, now).unwrap();
        for repo in obsolete {
            h.ack_layout_invalidation(&repo);
        }
        lanternfish_scm::hosts::gerrit::after_layout_reset(now)?;
        result = block_on(h.sync_perms_repo(id, &r));
    }
    result
}

pub fn gerrit_sync_repo(
    h: &lanternfish_scm::hosts::gerrit::GerritHost,
    id: &Identity,
    store: &mut lanternfish_scm::store::Store,
    repo: &str,
) -> Result<lanternfish_scm::model::PermSnapshot, lanternfish_scm::error::HostError> {
    let snap = gerrit_derive_repo(
        h,
        id,
        store,
        repo,
        lanternfish_scm::model::UnixMillis::now(),
    )?;
    let outcome = lanternfish_scm::hosts::gerrit::apply_structure(
        store,
        h,
        &snap,
        &ok_assessment(),
        lanternfish_scm::model::UnixMillis::now(),
    )
    .expect("apply_structure");
    assert!(
        matches!(
            outcome,
            lanternfish_scm::store::SnapshotCommit::Committed { .. }
        ),
        "fixture structure snapshot was not committed: {outcome:?}"
    );
    Ok(snap)
}

/// The readers of every indexed ref, resolved through the store: the
/// `Repo` unit in repo mode, the ref's stored class otherwise (none:
/// nobody), held by the users whose snapshot grants it.
pub fn gerrit_store_readers(
    store: &lanternfish_scm::store::Store,
    host: &lanternfish_scm::model::HostId,
    indexed: &BTreeMap<String, Vec<String>>,
    user_snaps: &BTreeMap<String, lanternfish_scm::model::PermSnapshot>,
) -> BTreeMap<String, BTreeMap<String, BTreeSet<String>>> {
    use lanternfish_scm::model::{AclMode, AclUnit, HostRepoId};
    let mut out = BTreeMap::new();
    for (p, refs) in indexed {
        let key = RepoKey::new(host.clone(), HostRepoId::new(p).unwrap());
        let mode = store.acl_mode(&key).unwrap();
        let mut per_ref = BTreeMap::new();
        for r in refs {
            let unit = match mode {
                Some(AclMode::Repo) => Some(AclUnit::Repo { repo: key.clone() }),
                Some(AclMode::Classes) => {
                    store
                        .ref_class(&key, r)
                        .unwrap()
                        .map(|class| AclUnit::RepoRefClass {
                            repo: key.clone(),
                            class,
                        })
                }
                None => None,
            };
            let who: BTreeSet<String> = match unit {
                Some(u) => user_snaps
                    .iter()
                    .filter(|(_, s)| s.grants.iter().any(|g| g.unit == u))
                    .map(|(n, _)| n.clone())
                    .collect(),
                None => BTreeSet::new(),
            };
            per_ref.insert(r.clone(), who);
        }
        out.insert(p.clone(), per_ref);
    }
    out
}

/// The Gerrit version of [`matrix_mismatches`] (design §19.5, §19.6).
///
/// - Lists the host, derives every non-HIDDEN project's structure
///   (`sync_perms_repo`), then probes each user (`sync_perms_user`).
/// - Each structure is committed to a tempdir store (`apply_structure`),
///   and a ref's readers are resolved **through the store**, as `PermView`
///   will: the users holding the `Repo` unit in repo mode, the ref's
///   stored class otherwise (no class: nobody).
/// - **Every indexed ref** is compared, not just the rows of the file: a
///   ref without its own row must have the project's `*` readers. A class
///   that merges refs with different answers is therefore a mismatch.
/// - `*` rows: the users who can read at least one ref of the project.
/// - `anonymous` cannot be probed (`check.access` needs an account): a row
///   that lists it must come with a repo snapshot that discloses
///   `gerrit_anonymous_unprobed` and is incomplete; anonymous is then
///   dropped from the comparison (an under-grant, never a leak).
/// - `accounts` maps user names to numeric account ids; `indexed` maps a
///   project to its indexed ref names.
pub fn gerrit_matrix(
    h: &lanternfish_scm::hosts::gerrit::GerritHost,
    id: &Identity,
    expected: &[ExpectedRow],
    accounts: &BTreeMap<String, i64>,
    indexed: &BTreeMap<String, Vec<String>>,
) -> GerritMatrix {
    use lanternfish_scm::hosts::gerrit::loss;
    let mut out = GerritMatrix::default();
    let dir = tempfile::tempdir().unwrap();
    let mut store = gerrit_store(dir.path(), h, id);
    let repos = all_repos(h, id);
    for m in repos.iter().filter(|m| !m.disabled) {
        let name = m.key.repo.as_str().to_string();
        match gerrit_sync_repo(h, id, &mut store, &name) {
            Ok(s) => {
                out.repo_snaps.insert(name, s);
            }
            Err(e) => out.bad.push(format!("{name}: sync_perms_repo: {e}")),
        }
    }
    let by_id: BTreeMap<String, String> = accounts
        .iter()
        .map(|(u, n)| (n.to_string(), u.clone()))
        .collect();
    for (u, n) in accounts {
        let handle = UserCredHandle {
            identity: id.id.clone(),
            account: HostAccount {
                host: h.id().clone(),
                account: n.to_string(),
            },
        };
        match block_on(h.sync_perms_user(&handle)) {
            Ok(s) => {
                if !s.complete {
                    out.bad
                        .push(format!("user {u}: snapshot incomplete {:?}", s.lossy));
                }
                for g in &s.grants {
                    if !matches!(&g.subject, Subject::Account(a) if by_id.get(a) == Some(u)) {
                        out.bad.push(format!("user {u}: grant to {:?}", g.subject));
                    }
                }
                out.user_snaps.insert(u.clone(), s);
            }
            Err(e) => out.bad.push(format!("user {u}: sync_perms_user: {e}")),
        }
    }
    for p in indexed.keys() {
        if !out.repo_snaps.contains_key(p) {
            out.bad.push(format!("{p}: no structure snapshot"));
        }
    }
    out.readers = gerrit_store_readers(&store, h.id(), indexed, &out.user_snaps);
    let rows: Vec<&ExpectedRow> = expected.iter().filter(|r| r.applies_to("gerrit")).collect();
    let row_for = |p: &str, r: &str| {
        rows.iter()
            .find(|x| x.repo == p && x.r#ref == r)
            .map(|x| x.readers.clone())
    };
    let users: BTreeSet<String> = accounts.keys().cloned().collect();
    for p in rows.iter().map(|r| r.repo.clone()).collect::<BTreeSet<_>>() {
        let Some(star) = row_for(&p, "*") else {
            out.bad.push(format!("{p}: no * row"));
            continue;
        };
        if star.contains(ANONYMOUS) {
            let disclosed = out.repo_snaps.get(&p).is_some_and(|s| {
                !s.complete
                    && s.lossy
                        .contains(&LossReason::Other(loss::ANONYMOUS_UNPROBED.into()))
            });
            if !disclosed {
                out.bad
                    .push(format!("{p}: anonymous readers not disclosed as unprobed"));
            }
        }
        let Some(per_ref) = out.readers.get(&p) else {
            out.bad.push(format!("{p}: not derived"));
            continue;
        };
        for r in rows.iter().filter(|x| x.repo == p && x.r#ref != "*") {
            if !per_ref.contains_key(&r.r#ref) {
                out.bad.push(format!("{p} {}: ref not indexed", r.r#ref));
            }
        }
        let mut any = BTreeSet::new();
        for (r, got) in per_ref {
            any.extend(got.iter().cloned());
            let want: BTreeSet<String> = row_for(&p, r)
                .unwrap_or_else(|| star.clone())
                .intersection(&users)
                .cloned()
                .collect();
            if got != &want {
                out.bad
                    .push(format!("{p} {r}: readers {got:?}, expected {want:?}"));
            }
        }
        let want: BTreeSet<String> = star.intersection(&users).cloned().collect();
        if any != want {
            out.bad
                .push(format!("{p} *: readers {any:?}, expected {want:?}"));
        }
    }
    out
}

/// The GitHub version of [`matrix_mismatches`] (`fixtures/github/
/// expected.tsv`).
///
/// - Grants name numeric account ids; `names` maps them to fixture names.
/// - `kind` selects the rows (`github` for a cloud host, `github-server`
///   for a server host); `AllAuthenticated` reaches every fixture account,
///   `Anonymous` every account and `anonymous`.
/// - Readers are compared as exact sets, so a reader too many (a leak) and
///   a reader too few (a false negative) are both mismatches. Every listed
///   repo must have a row, and every row a listed repo.
pub fn github_matrix_mismatches(
    h: &GitHubHost,
    id: &Identity,
    expected: &[ExpectedRow],
    kind: &str,
    names: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut bad = Vec::new();
    let repos = all_repos(h, id);
    let universe = Universe {
        accounts: USERS.iter().map(|s| s.to_string()).collect(),
        restricted: BTreeSet::new(),
    };
    let principals: BTreeSet<String> = USERS
        .iter()
        .map(|s| s.to_string())
        .chain([ANONYMOUS.to_string()])
        .collect();
    let rows: Vec<&ExpectedRow> = expected.iter().filter(|r| r.applies_to(kind)).collect();
    for m in &repos {
        let name = short_name(m);
        let snap = match block_on(h.sync_perms_repo(id, &m.key.repo)) {
            Ok(s) => s,
            Err(e) => {
                bad.push(format!("{name}: sync_perms_repo: {e}"));
                continue;
            }
        };
        if snap.complete != snap.lossy.is_empty() {
            bad.push(format!("{name}: complete flag disagrees with lossy"));
        }
        let got: BTreeSet<String> = repo_readers(&snap, &BTreeMap::new(), &universe)
            .into_iter()
            .map(|a| names.get(&a).cloned().unwrap_or(a))
            .filter(|a| principals.contains(a))
            .collect();
        match rows.iter().find(|r| r.repo == name && r.r#ref == "*") {
            None => bad.push(format!("{name}: listed but has no {kind} row")),
            Some(r) if r.readers != got => {
                bad.push(format!("{name}: readers {got:?}, expected {:?}", r.readers))
            }
            Some(_) => {}
        }
    }
    for r in &rows {
        if !repos.iter().any(|m| short_name(m) == r.repo) {
            bad.push(format!("{}: row but repo not listed", r.repo));
        }
    }
    bad
}

/// TM-G18 (security-gaps §4.2): every recorded request of a fake transport
/// built with `origin` obeys the `UreqTransport` path rule (starts with
/// `/`, not `//`, no control character or fragment) and its full URL
/// (`origin + path_and_query`) parses back to exactly `origin`.
pub fn assert_on_origin(origin: &str, paths: &[String]) {
    assert!(!paths.is_empty(), "nothing was requested");
    for p in paths {
        assert!(p.starts_with('/') && !p.starts_with("//"), "{p:?}");
        assert!(!p.chars().any(|c| c.is_control() || c == '#'), "{p:?}");
        assert_eq!(
            lanternfish_scm::http::origin_of(&format!("{origin}{p}")).as_deref(),
            Some(origin),
            "{p:?}"
        );
    }
}

/// Page tokens a hostile store row or caller could hand an adapter: none
/// may ever become a request elsewhere.
pub const HOSTILE_TOKENS: &[&str] = &[
    "@evil.example.test",
    "//evil.example.test/x",
    "%2F%2Fevil.example.test",
    "https://evil.example.test/x",
    "2?x=1",
    "2#x",
    "2\nx",
    "-1",
    "0",
    "99999999999999999999",
    "1/../../x",
    "",
];

/// `list_repos` with each [`HOSTILE_TOKENS`] token: a `Protocol` error (or
/// an empty last page), and nothing sent off the origin. `sent` returns
/// the requests recorded so far.
pub fn hostile_tokens_stay_home(
    h: &dyn CodeHost,
    id: &Identity,
    origin: &str,
    sent: &dyn Fn() -> Vec<String>,
) {
    for tok in HOSTILE_TOKENS {
        let before = sent().len();
        let r = block_on(h.list_repos(id, Some(lanternfish_scm::host::PageToken(tok.to_string()))));
        match r {
            Err(e) => assert_eq!(
                e.class(),
                lanternfish_scm::error::ErrorClass::Protocol,
                "{tok:?}: {e}"
            ),
            Ok(p) => assert!(p.items.is_empty() && p.next.is_none(), "{tok:?}: {p:?}"),
        }
        let after = sent();
        if after.len() > before {
            assert_on_origin(origin, &after[before..]);
        }
    }
}
