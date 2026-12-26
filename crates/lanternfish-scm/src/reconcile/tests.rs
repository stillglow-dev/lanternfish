use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::*;
use crate::advertise::{AdvertCaps, Advertisement, GitAdvertiser};
use crate::cost::Budget;
use crate::fetch::{FetcherConfig, HardenedFetcher, LocalTip, MirrorLock};
use crate::hosts::plain_git::{PlainGitHost, PlainGitRepo, sync_inventory};
use crate::model::{HostId, RepoEvent, Visibility};
use crate::sink::testing::Recorder;
use crate::store::OutboxEvent;
use crate::testgit::{Remote, connected, ident, opts};
use crate::testkit;

// ---- pure diff --------------------------------------------------------------

fn t(name: &str, n: u64) -> RefTip {
    RefTip::new(name, testkit::oid(n), None).unwrap()
}

fn map(tips: &[RefTip]) -> BTreeMap<String, RefTip> {
    tips.iter().map(|t| (t.name.clone(), t.clone())).collect()
}

fn names(tips: &[RefTip]) -> BTreeSet<String> {
    tips.iter().map(|t| t.name.clone()).collect()
}

#[test]
fn diff_classifies_creates_updates_deletes() {
    let stored = map(&[
        t("refs/heads/main", 1),
        t("refs/heads/a", 2),
        t("refs/heads/gone", 3),
    ]);
    let desired = map(&[
        t("refs/heads/main", 1),
        t("refs/heads/a", 9),
        t("refs/heads/new", 4),
    ]);
    let adv = names(&[
        t("refs/heads/main", 1),
        t("refs/heads/a", 9),
        t("refs/heads/new", 4),
    ]);
    let d = diff(
        &desired,
        &BTreeMap::new(),
        &stored,
        &adv,
        Some("refs/heads/main"),
        &BTreeMap::new(),
        &ReconcileConfig::default(),
        UnixMillis(1000),
    );
    assert_eq!(
        d.upserts.keys().collect::<Vec<_>>(),
        ["refs/heads/a", "refs/heads/new"]
    );
    assert_eq!(d.deletes.keys().collect::<Vec<_>>(), ["refs/heads/gone"]);
    assert!(d.held.is_empty());
    assert_eq!(d.suspect, None);
}

/// S2: a suspect advertisement never deletes at once.
#[test]
fn delete_guard_cases() {
    let cfg = ReconcileConfig::default();
    let now = UnixMillis(1_000_000);
    let mut many: Vec<RefTip> = (0..20).map(|i| t(&format!("refs/heads/b{i}"), i)).collect();
    many.push(t("refs/heads/main", 100));
    let stored = map(&many);
    let run = |desired: &BTreeMap<String, RefTip>,
               adv: &BTreeSet<String>,
               holds: &BTreeMap<String, UnixMillis>,
               now: UnixMillis| {
        diff(
            desired,
            &BTreeMap::new(),
            &stored,
            adv,
            Some("refs/heads/main"),
            holds,
            &cfg,
            now,
        )
    };

    // Empty advertisement.
    let d = run(&BTreeMap::new(), &BTreeSet::new(), &BTreeMap::new(), now);
    assert_eq!(d.suspect, Some(Suspect::EmptyAdvertisement));
    assert!(d.deletes.is_empty());
    assert_eq!(d.held.len(), 21);

    // Default branch absent (even one delete is held).
    let keep: Vec<RefTip> = many[..20].to_vec();
    let d = run(&map(&keep), &names(&keep), &BTreeMap::new(), now);
    assert_eq!(d.suspect, Some(Suspect::DefaultBranchAbsent));
    assert_eq!(d.held.keys().collect::<Vec<_>>(), ["refs/heads/main"]);

    // Too many deletes: 11 of 21 (> 50 %, > 10).
    let keep: Vec<RefTip> = many[11..].to_vec();
    let d = run(&map(&keep), &names(&keep), &BTreeMap::new(), now);
    assert_eq!(d.suspect, Some(Suspect::TooManyDeletes));
    assert_eq!(d.held.len(), 11);
    // Ten deletes of 21 is fine.
    let keep: Vec<RefTip> = many[10..].to_vec();
    let d = run(&map(&keep), &names(&keep), &BTreeMap::new(), now);
    assert_eq!(d.suspect, None);
    assert_eq!(d.deletes.len(), 10);

    // A held delete is applied only after the confirm gap, from its
    // first-seen time (which survives restarts via the store).
    let keep: Vec<RefTip> = many[11..].to_vec();
    let first = run(&map(&keep), &names(&keep), &BTreeMap::new(), now);
    let later = UnixMillis(now.0 + 59_000);
    let d = run(&map(&keep), &names(&keep), &first.held, later);
    assert!(d.deletes.is_empty());
    assert_eq!(d.held, first.held, "first-seen times are kept");
    let d = run(
        &map(&keep),
        &names(&keep),
        &first.held,
        UnixMillis(now.0 + 60_000),
    );
    assert_eq!(d.deletes.len(), 11);
    assert!(d.held.is_empty());
}

// ---- real-git fixture -------------------------------------------------------

fn host_id() -> HostId {
    HostId::new("plain").unwrap()
}

/// A reconcile fixture over one `file://` bare remote. Everything lives
/// under `root`, so a child process can reopen it.
struct Fx {
    host: PlainGitHost,
    store: Store,
    fetcher: HardenedFetcher,
    adv: GitAdvertiser,
    key: RepoKey,
    budget: Budget,
    policy: PolicySet,
    ident: Identity,
    cfg: ReconcileConfig,
    prs: Option<Box<dyn PrSources>>,
    loc: Option<Box<dyn GitLocation>>,
}

fn remote_dir(root: &Path) -> PathBuf {
    root.join("remote.git")
}

impl Fx {
    fn open(root: &Path) -> Self {
        let url = format!("file://{}", remote_dir(root).display());
        let git = opts(&root.join("tmp"));
        let host = PlainGitHost::new(
            host_id(),
            vec![PlainGitRepo {
                repo_id: "plain/remote".into(),
                url: url.clone(),
                default_branch: None,
                visibility: Visibility::Private,
            }],
            git.clone(),
        )
        .unwrap();
        let mut store = testkit::open_store(&root.join("state"), &host_id());
        sync_inventory(&mut store, &host, UnixMillis(1)).unwrap();
        let key = host.metas()[0].key.clone();
        let mut fcfg = FetcherConfig::new(root.join("mirrors"), git.clone());
        fcfg.poll_interval = Duration::from_millis(5);
        Self {
            host,
            store,
            fetcher: HardenedFetcher::new(fcfg),
            adv: GitAdvertiser {
                opts: git,
                caps: AdvertCaps::default(),
            },
            key,
            budget: testkit::budget(crate::hosts::plain_git::BUCKET),
            policy: testkit::default_policy(),
            ident: testkit::identity(&host_id()),
            cfg: ReconcileConfig::default(),
            prs: None,
            loc: None,
        }
    }

    fn run_with(
        &mut self,
        fetcher: Option<&dyn RefFetcher>,
        hook: Option<&(dyn Fn(Step) + Sync)>,
        now: UnixMillis,
    ) -> Result<Outcome, ReconcileError> {
        let r = Reconciler {
            host: &self.host,
            identity: &self.ident,
            policy: &self.policy,
            advertiser: &self.adv,
            fetcher: fetcher.unwrap_or(&self.fetcher),
            cred: GitCred::none(),
            cfg: self.cfg,
            hook,
            pr_sources: self.prs.as_deref(),
            location: self.loc.as_deref(),
        };
        r.reconcile(
            &mut self.store,
            &mut self.budget,
            &self.key,
            ChangeCause::Poll,
            Tier::WarmCold,
            now,
            &mut |_| None,
        )
    }

    fn run(&mut self, now: UnixMillis) -> Outcome {
        self.run_with(None, None, now).unwrap()
    }

    fn changes(&mut self, now: UnixMillis) -> Vec<RefChange> {
        match self.run(now) {
            Outcome::Committed { changes, .. } => changes,
            o => panic!("not committed: {o:?}"),
        }
    }

    fn mirror(&self) -> PathBuf {
        self.store
            .repo(&self.key)
            .unwrap()
            .unwrap()
            .mirror_path
            .unwrap()
    }

    fn stored(&self) -> BTreeMap<String, String> {
        self.store
            .ref_tips(&self.key)
            .unwrap()
            .into_iter()
            .map(|(n, t)| (n, t.oid.as_str().to_string()))
            .collect()
    }
}

/// The invariants every state (including one a SIGKILL left) must hold:
/// every stored tip's objects are in the mirror (no torn tips), replaying
/// the outbox from empty yields the stored tips, and each ref's
/// generations are gap-free.
fn check_invariants(store: &Store, key: &RepoKey) -> usize {
    let tips = store.ref_tips(key).unwrap();
    if let Some(m) = store.repo(key).unwrap().unwrap().mirror_path {
        for t in tips.values() {
            assert!(
                connected(&m, t.oid.as_str()),
                "torn tip: {} -> {} not in the mirror",
                t.name,
                t.oid.as_str()
            );
        }
    } else {
        assert!(tips.is_empty());
    }
    let mut replay: BTreeMap<String, RefTip> = BTreeMap::new();
    let mut gens: BTreeMap<String, u64> = BTreeMap::new();
    let mut n = 0;
    for e in store.pending_outbox(usize::MAX >> 1).unwrap() {
        let OutboxEvent::Ref(c) = e else { continue };
        n += 1;
        let g = gens.entry(c.r#ref.clone()).or_default();
        *g += 1;
        assert_eq!(c.generation, *g, "generation gap on {}", c.r#ref);
        assert_eq!(
            replay.get(&c.r#ref),
            c.old.as_ref(),
            "old mismatch on {}",
            c.r#ref
        );
        match c.new {
            Some(t) => replay.insert(c.r#ref.clone(), t),
            None => replay.remove(&c.r#ref),
        };
    }
    assert_eq!(replay, tips, "outbox replay != stored tips");
    n
}

/// Records which refs each fetch asked for.
struct Counting<'a> {
    inner: &'a dyn RefFetcher,
    fetches: Mutex<Vec<Vec<String>>>,
}

impl RefFetcher for Counting<'_> {
    fn ensure_mirror(&self, key: &RepoKey) -> Result<MirrorHandle, HostError> {
        self.inner.ensure_mirror(key)
    }
    fn lock(&self, m: &MirrorHandle) -> Result<MirrorLock, HostError> {
        self.inner.lock(m)
    }
    fn local_tips(&self, m: &MirrorHandle) -> Result<BTreeMap<String, LocalTip>, HostError> {
        self.inner.local_tips(m)
    }
    fn fetch_refs(
        &self,
        m: &MirrorHandle,
        url: &str,
        refs: &[String],
        cred: &GitCred,
        max_bytes: u64,
    ) -> Result<FetchOutcome, HostError> {
        self.fetches.lock().unwrap().push(refs.to_vec());
        self.inner.fetch_refs(m, url, refs, cred, max_bytes)
    }
    fn delete_local_refs(&self, m: &MirrorHandle, refs: &[String]) -> Result<(), HostError> {
        self.inner.delete_local_refs(m, refs)
    }
    fn tip_times(
        &self,
        m: &MirrorHandle,
        refs: &[String],
    ) -> Result<BTreeMap<String, UnixMillis>, HostError> {
        self.inner.tip_times(m, refs)
    }
    fn ensure_lossless_refs(&self, m: &MirrorHandle) -> Result<bool, HostError> {
        self.inner.ensure_lossless_refs(m)
    }
}

fn by_ref(changes: &[RefChange]) -> BTreeMap<&str, (Option<&str>, Option<&str>)> {
    changes
        .iter()
        .map(|c| {
            (
                c.r#ref.as_str(),
                (
                    c.old.as_ref().map(|t| t.oid.as_str()),
                    c.new.as_ref().map(|t| t.oid.as_str()),
                ),
            )
        })
        .collect()
}

/// A scripted [`GitLocation`]: answers in order (then `Ok`), and records
/// the URL of every call.
#[derive(Default)]
struct Scripted {
    answers: Mutex<Vec<Result<(), HostError>>>,
    calls: std::sync::Arc<Mutex<Vec<String>>>,
    /// R83 T-1: what `confirmed_since` answers; `evict` clears it, as
    /// the daemon's map does.
    since: Mutex<Option<UnixMillis>>,
    /// R83 T-1: `evict` calls.
    evicts: std::sync::Arc<Mutex<usize>>,
    /// R83: a log shared with an advertiser, to order checks against
    /// advertisements.
    events: Option<Events>,
    /// R83 review L-1: `evict` leaves `since` set, like the trait's
    /// default no-op, so only the in-call rule can force G.
    evict_keeps_since: bool,
}

impl GitLocation for Scripted {
    fn confirm_location(&self, _repo: &RepoMeta, url: &str) -> Result<(), HostError> {
        self.calls.lock().unwrap().push(url.to_string());
        if let Some(e) = &self.events {
            e.lock().unwrap().push("check");
        }
        let mut a = self.answers.lock().unwrap();
        if a.is_empty() { Ok(()) } else { a.remove(0) }
    }
    fn confirmed_since(&self, _repo: &RepoMeta, _url: &str) -> Option<UnixMillis> {
        *self.since.lock().unwrap()
    }
    fn evict(&self, _repo: &RepoMeta) {
        *self.evicts.lock().unwrap() += 1;
        if !self.evict_keeps_since {
            *self.since.lock().unwrap() = None;
        }
    }
}

/// R83: one ordered log of location checks and advertisements.
type Events = std::sync::Arc<Mutex<Vec<&'static str>>>;

fn scripted(
    answers: Vec<Result<(), HostError>>,
) -> (Box<dyn GitLocation>, std::sync::Arc<Mutex<Vec<String>>>) {
    let s = Scripted {
        answers: Mutex::new(answers),
        ..Default::default()
    };
    let calls = s.calls.clone();
    (Box::new(s), calls)
}

fn moved() -> HostError {
    HostError::Transient {
        detail: "the git URL no longer names this repository".into(),
    }
}

/// The location check (`scm-github.md` §5.5) brackets every git exchange:
/// refused before the advertisement, nothing is fetched or committed;
/// refused after the fetch, the fetched refs leave the mirror and nothing
/// is committed; a throttle defers. Both checks see the URL git uses.
#[test]
fn location_check_brackets_the_git_exchange() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    let url = format!("file://{}", remote_dir(d.path()).display());
    let inner = fx.fetcher.clone();
    let counting = Counting {
        inner: &inner,
        fetches: Mutex::new(vec![]),
    };

    // Refused before any git exchange (each attempt asks again).
    let (loc, calls) = scripted(vec![Err(moved()), Err(moved())]);
    fx.loc = Some(loc);
    let e = fx
        .run_with(Some(&counting), None, UnixMillis(10))
        .unwrap_err();
    assert!(
        matches!(e, ReconcileError::Host(HostError::Transient { .. })),
        "{e:?}"
    );
    assert_eq!(*calls.lock().unwrap(), [url.clone(), url.clone()]);
    assert!(
        counting.fetches.lock().unwrap().is_empty(),
        "nothing fetched"
    );
    assert!(fx.stored().is_empty());

    // Refused after the fetch: the fetched refs leave the mirror.
    let (loc, calls) = scripted(vec![Ok(()), Err(moved()), Err(moved())]);
    fx.loc = Some(loc);
    assert!(fx.run_with(Some(&counting), None, UnixMillis(20)).is_err());
    assert_eq!(calls.lock().unwrap().len(), 3);
    assert_eq!(counting.fetches.lock().unwrap().len(), 1);
    assert!(fx.stored().is_empty(), "nothing committed");
    let m = MirrorHandle { dir: fx.mirror() };
    assert!(
        fx.fetcher.local_tips(&m).unwrap().is_empty(),
        "fetched refs dropped"
    );

    // A throttled check defers, without a git exchange.
    let (loc, _) = scripted(vec![Err(HostError::Throttled {
        retry_after: Some(Duration::from_secs(30)),
        bucket: crate::error::BucketId("b".into()),
    })]);
    fx.loc = Some(loc);
    assert!(matches!(
        fx.run_with(Some(&counting), None, UnixMillis(30)).unwrap(),
        Outcome::Deferred { .. }
    ));
    assert_eq!(counting.fetches.lock().unwrap().len(), 1);

    // Confirmed before and after: committed.
    let (loc, calls) = scripted(vec![]);
    fx.loc = Some(loc);
    fx.budget = testkit::budget(crate::hosts::plain_git::BUCKET);
    let ch = fx.changes(UnixMillis(100_000));
    assert_eq!(ch.len(), 1);
    assert_eq!(calls.lock().unwrap().len(), 2, "pre and post fetch");
    check_invariants(&fx.store, &fx.key);
}

#[test]
fn bootstrap_then_only_changed_refs_are_fetched() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    let main = r.advance("refs/heads/main");
    let feat = r.advance("refs/heads/feature");
    let tag = r.annotated_tag("refs/tags/v1", &main);
    r.set("refs/tags/light", &main);
    let mut fx = Fx::open(d.path());

    let ch = fx.changes(UnixMillis(10));
    assert_eq!(ch.len(), 4);
    assert!(ch.iter().all(|c| c.old.is_none()));
    let v1 = ch.iter().find(|c| c.r#ref == "refs/tags/v1").unwrap();
    let v1 = v1.new.as_ref().unwrap();
    assert_eq!(v1.oid.as_str(), tag);
    assert_eq!(v1.peeled.as_ref().unwrap().as_str(), main);
    assert_eq!(fx.stored().len(), 4);
    check_invariants(&fx.store, &fx.key);
    // HEAD taught the repo its default branch.
    assert_eq!(
        fx.store
            .repo(&fx.key)
            .unwrap()
            .unwrap()
            .default_branch
            .as_deref(),
        Some("refs/heads/main")
    );

    // Idempotent: nothing moved, nothing fetched.
    let inner = fx.fetcher.clone();
    let counting = Counting {
        inner: &inner,
        fetches: Mutex::new(vec![]),
    };
    match fx.run_with(Some(&counting), None, UnixMillis(20)).unwrap() {
        Outcome::Committed { changes, .. } => assert!(changes.is_empty()),
        o => panic!("{o:?}"),
    }
    assert!(counting.fetches.lock().unwrap().is_empty());

    // Advance, force-update to an unrelated root, delete, create.
    let main2 = r.advance("refs/heads/main");
    let root2 = r.commit(None);
    r.set("refs/heads/feature", &root2);
    r.delete("refs/tags/light");
    let new = r.advance("refs/heads/new");
    let out = fx.run_with(Some(&counting), None, UnixMillis(30)).unwrap();
    let Outcome::Committed { changes, .. } = out else {
        panic!("{out:?}")
    };
    let got = by_ref(&changes);
    assert_eq!(got.len(), 4, "{got:?}");
    assert_eq!(
        got["refs/heads/main"],
        (Some(main.as_str()), Some(main2.as_str()))
    );
    assert_eq!(
        got["refs/heads/feature"],
        (Some(feat.as_str()), Some(root2.as_str()))
    );
    assert_eq!(got["refs/tags/light"], (Some(main.as_str()), None));
    assert_eq!(got["refs/heads/new"], (None, Some(new.as_str())));
    let fetched = counting.fetches.lock().unwrap().clone();
    assert_eq!(
        fetched,
        vec![vec![
            "refs/heads/feature".to_string(),
            "refs/heads/main".into(),
            "refs/heads/new".into()
        ]],
        "only the changed refs are fetched"
    );
    check_invariants(&fx.store, &fx.key);
    assert_eq!(fx.stored(), r.refs());
    // The mirror holds exactly the stored refs.
    let local = fx
        .fetcher
        .local_tips(&MirrorHandle { dir: fx.mirror() })
        .unwrap();
    assert_eq!(
        local.keys().collect::<Vec<_>>(),
        fx.stored().keys().collect::<Vec<_>>()
    );

    // The event stream: outbox order, replays to the stored tips.
    let rec = Recorder::default();
    let none = NullSinks;
    let sinks = crate::store::Sinks {
        refs: &rec,
        repos: &none,
        acl: &none,
    };
    while fx.store.dispatch_once(&sinks, 3, UnixMillis(40)).unwrap() > 0 {}
    let seen = rec.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 8);
    assert!(seen.windows(2).all(|w| w[0].seq < w[1].seq));
    let mut replay = BTreeMap::new();
    for c in &seen {
        match &c.new {
            Some(t) => replay.insert(c.r#ref.clone(), t.oid.as_str().to_string()),
            None => replay.remove(&c.r#ref),
        };
    }
    assert_eq!(replay, fx.stored());
}

struct NullSinks;
impl crate::sink::RepoEventSink for NullSinks {
    fn deliver(&self, _b: &[crate::model::RepoEvent]) -> anyhow::Result<()> {
        Ok(())
    }
}
impl crate::sink::AclSink for NullSinks {
    fn publish(&self, _d: &crate::sink::AclDelta) -> anyhow::Result<()> {
        Ok(())
    }
}

/// S2 end to end, and the hold survives a restart (store reopen).
#[test]
fn mass_delete_is_held_until_confirmed() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    for i in 0..12 {
        r.advance(&format!("refs/heads/b{i}"));
    }
    let mut fx = Fx::open(d.path());
    assert_eq!(fx.changes(UnixMillis(1_000)).len(), 13);
    for i in 0..11 {
        r.delete(&format!("refs/heads/b{i}"));
    }
    let moved = r.advance("refs/heads/b11");
    let out = fx.run(UnixMillis(2_000));
    let Outcome::Committed {
        changes,
        held,
        suspect,
        ..
    } = out
    else {
        panic!("{out:?}")
    };
    assert_eq!(suspect, Some(Suspect::TooManyDeletes));
    assert_eq!(held.len(), 11);
    // Updates proceed while deletes wait.
    assert_eq!(by_ref(&changes)["refs/heads/b11"].1, Some(moved.as_str()));
    assert_eq!(fx.stored().len(), 13);
    check_invariants(&fx.store, &fx.key);

    // Restart: the first-seen time is persisted.
    drop(fx);
    let mut fx = Fx::open(d.path());
    let Outcome::Committed { held, changes, .. } = fx.run(UnixMillis(61_000)) else {
        panic!()
    };
    assert_eq!(held.len(), 11);
    assert!(changes.is_empty());
    let ch = fx.changes(UnixMillis(62_000));
    assert_eq!(ch.len(), 11);
    assert!(ch.iter().all(|c| c.new.is_none() && c.reason.is_none()));
    assert_eq!(fx.stored(), r.refs());
    check_invariants(&fx.store, &fx.key);
}

/// S5: a ref the policy newly excludes is a delete with a reason; one never
/// indexed is recorded as dropped.
#[test]
fn policy_drops_carry_reasons() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    r.advance("refs/heads/wip/x");
    let mut fx = Fx::open(d.path());
    assert_eq!(fx.changes(UnixMillis(10)).len(), 2);
    fx.policy = testkit::policy(r#"{"default": {"refs": {"exclude": ["refs/heads/wip/**"]}}}"#);
    r.advance("refs/heads/wip/y");
    let ch = fx.changes(UnixMillis(20));
    assert_eq!(ch.len(), 1);
    assert_eq!(ch[0].r#ref, "refs/heads/wip/x");
    assert!(ch[0].new.is_none() && ch[0].reason.is_some(), "{:?}", ch[0]);
    let dropped = fx.store.dropped_refs(&fx.key).unwrap();
    assert!(
        dropped.iter().any(|(n, _)| n == "refs/heads/wip/y"),
        "{dropped:?}"
    );
    check_invariants(&fx.store, &fx.key);
}

/// Re-serves the real advertisement through the parser with hostile
/// lines appended: names with control bytes (R19).
struct HostileAdv<'a> {
    inner: &'a GitAdvertiser,
    extra: Vec<u8>,
}

impl Advertiser for HostileAdv<'_> {
    fn advertise(
        &self,
        remote: &GitRemote,
        cred: &GitCred,
        known: &std::sync::Arc<BTreeSet<String>>,
    ) -> Result<Advertisement, HostError> {
        let real = self.inner.advertise(remote, cred, known)?;
        let mut out = Vec::new();
        if let Some(h) = &real.head {
            out.extend_from_slice(format!("ref: {h}\tHEAD\n").as_bytes());
        }
        for t in &real.tips {
            out.extend_from_slice(format!("{}\t{}\n", t.oid.as_str(), t.name).as_bytes());
            if let Some(p) = &t.peeled {
                out.extend_from_slice(format!("{}\t{}^{{}}\n", p.as_str(), t.name).as_bytes());
            }
        }
        out.extend_from_slice(&self.extra);
        crate::advertise::parse_ls_remote(&out, &self.inner.caps, known)
    }
}

/// R19: an advertised name with a control byte is counted as unnameable
/// and never stored: `ref_dropped` (read by the pending view and, later,
/// operator listings) holds no raw ESC/CR, while a printable invalid name
/// is still recorded. A row an older version stored is removed.
#[test]
fn control_byte_names_are_never_stored() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    let main = r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    // A row an older version wrote from a hostile advertisement.
    {
        let raw = rusqlite::Connection::open(crate::store::default_path(&d.path().join("state")))
            .unwrap();
        raw.execute(
            "INSERT INTO ref_dropped (repo_key, ref_name, oid, reason, since) VALUES (?1, ?2, NULL, 'invalid_name', 1)",
            rusqlite::params![fx.key.encode(), "refs/heads/old\u{1b}]0;x\u{7}"],
        )
        .unwrap();
    }
    let o = main.as_str();
    let mut extra = Vec::new();
    for n in [
        "refs/heads/evil\u{1b}[31m",
        "refs/heads/cr\rlf",
        "refs/tags/del\u{7f}",
        "refs/heads/a..b",
    ] {
        extra.extend_from_slice(format!("{o}\t{n}\n").as_bytes());
    }
    let adv = HostileAdv {
        inner: &fx.adv,
        extra,
    };
    let r = Reconciler {
        host: &fx.host,
        identity: &fx.ident,
        policy: &fx.policy,
        advertiser: &adv,
        fetcher: &fx.fetcher,
        cred: GitCred::none(),
        cfg: fx.cfg,
        hook: None,
        pr_sources: None,
        location: None,
    };
    let out = r
        .reconcile(
            &mut fx.store,
            &mut fx.budget,
            &fx.key,
            ChangeCause::Poll,
            Tier::WarmCold,
            UnixMillis(10),
            &mut |_| None,
        )
        .unwrap();
    assert!(matches!(out, Outcome::Committed { .. }), "{out:?}");
    assert_eq!(fx.stored().keys().collect::<Vec<_>>(), ["refs/heads/main"]);
    let dropped = fx.store.dropped_refs(&fx.key).unwrap();
    assert_eq!(
        dropped,
        vec![("refs/heads/a..b".to_string(), DropReason::InvalidName)],
        "leak: a raw control byte reached ref_dropped"
    );
    assert!(
        fx.store
            .dropped_ref_info(&fx.key)
            .unwrap()
            .keys()
            .all(|n| !has_control_byte(n))
    );
    // R117: the three are counted with the commit, never named.
    assert_eq!(fx.store.ref_state().unwrap()[&fx.key].unnameable, 3);
    // The store refuses one too, without echoing it.
    let e = fx
        .store
        .record_dropped(
            &fx.key,
            &[("refs/heads/x\u{1b}".into(), None, DropReason::InvalidName)],
            UnixMillis(11),
        )
        .unwrap_err();
    assert!(!e.to_string().contains('\u{1b}'), "{e}");
    check_invariants(&fx.store, &fx.key);
}

/// What one failed reconcile left for the operator: the error's Display
/// (`TickReport.failed`, which the daemon logs as `reconcile_failed`'s
/// `error`), and the whole schedule row (`last_error`, read by the
/// startup events, and every other field).
#[derive(Debug, PartialEq)]
struct FailureTrace {
    failed: Vec<String>,
    row: crate::store::ScheduleRow,
}

/// How the extra ref of [`failed_round`] fails the fetch.
#[derive(Clone, Copy, PartialEq)]
enum Vanish {
    /// On the remote, deleted right after each advertisement; re-created
    /// before each one (a branch that churns), so every attempt races.
    Churn,
    /// Never on the remote; every advertisement names it anyway (a line
    /// appended to the real one, with an oid nobody has).
    Absent,
}

/// Re-creates `name` at `oid` on the remote before each advertisement
/// (the [`Vanish::Churn`] fixture; the hook deletes it after).
struct ChurnAdv<'a> {
    inner: &'a GitAdvertiser,
    remote: Remote,
    name: String,
    oid: String,
}

impl Advertiser for ChurnAdv<'_> {
    fn advertise(
        &self,
        remote: &GitRemote,
        cred: &GitCred,
        known: &std::sync::Arc<BTreeSet<String>>,
    ) -> Result<Advertisement, HostError> {
        self.remote.set(&self.name, &self.oid);
        self.inner.advertise(remote, cred, known)
    }
}

/// R77: one reconcile, with `attempts`, of a remote holding `main` and
/// `extra_ref` (see [`Vanish`]) through [`crate::driver::SyncLoop::run_one`],
/// so the schedule row is the real one.
fn failed_round(extra_ref: &str, how: Vanish, attempts: u32) -> FailureTrace {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let churn_oid = (how == Vanish::Churn).then(|| r.advance(extra_ref));
    let mut fx = Fx::open(d.path());
    fx.cfg.attempts = attempts;
    let hostile = HostileAdv {
        inner: &fx.adv,
        extra: if how == Vanish::Absent {
            format!("{}\t{extra_ref}\n", "e".repeat(40)).into_bytes()
        } else {
            Vec::new()
        },
    };
    let churn = churn_oid.map(|oid| ChurnAdv {
        inner: &fx.adv,
        remote: r.clone(),
        name: extra_ref.to_owned(),
        oid,
    });
    let adv: &dyn Advertiser = match &churn {
        Some(c) => c,
        None => &hostile,
    };
    let deleter = r.clone();
    let name = extra_ref.to_owned();
    let hook = move |s: Step| {
        if how == Vanish::Churn && s == Step::Advertised {
            deleter.delete(&name);
        }
    };
    let now = UnixMillis(1_000_000);
    let mut lp = crate::driver::SyncLoop {
        reconciler: Reconciler {
            host: &fx.host,
            identity: &fx.ident,
            policy: &fx.policy,
            advertiser: adv,
            fetcher: &fx.fetcher,
            cred: GitCred::none(),
            cfg: fx.cfg,
            hook: Some(&hook),
            pr_sources: None,
            location: None,
        },
        scheduler: crate::schedule::Scheduler::new(crate::schedule::ScheduleConfig::default(), 7),
        budget: testkit::budget(crate::hosts::plain_git::BUCKET),
    };
    lp.load(&fx.store, now).unwrap();
    let mut report = crate::driver::TickReport::default();
    lp.run_one(
        &mut fx.store,
        &fx.key,
        ChangeCause::Poll,
        Tier::WarmCold,
        now,
        &mut report,
    )
    .unwrap();
    assert!(fx.stored().is_empty(), "committed: {:?}", fx.stored());
    let row = fx
        .store
        .schedule_rows_for_host(&host_id())
        .unwrap()
        .into_iter()
        .find(|r| r.repo == fx.key)
        .expect("schedule row");
    // The repo key holds the fixture's temporary path, which differs
    // between runs; every other field is compared.
    let row = crate::store::ScheduleRow {
        repo: RepoKey::new(host_id(), crate::model::HostRepoId::new("fixture").unwrap()),
        ..row
    };
    FailureTrace {
        failed: report.failed.into_iter().map(|(_, e)| e).collect(),
        row,
    }
}

/// R77 (R19 review MEDIUM): a selected branch deleted between the
/// advertisement and the fetch makes git print `couldn't find remote ref
/// refs/heads/<name>`. Neither the error (logged as `reconcile_failed`)
/// nor the schedule row (`last_error`, read by the startup reports) names
/// it, and both are byte-identical to the same failure for a ref that
/// never existed: hidden and absent look the same. At one attempt (one
/// race), and at the default two (the reconcile re-advertises once after
/// a transient failure, `ReconcileConfig::attempts`, so the operator sees
/// the error when the ref churns past both).
#[test]
fn a_ref_deleted_before_the_fetch_is_never_named() {
    let default_attempts = ReconcileConfig::default().attempts;
    assert_eq!(default_attempts, 2);
    for attempts in [1, default_attempts] {
        let hidden = failed_round("refs/heads/hidden-secret-branch", Vanish::Churn, attempts);
        let absent = failed_round("refs/heads/x", Vanish::Absent, attempts);
        let text = format!("{hidden:?}");
        assert!(
            !text.contains("hidden-secret") && !text.contains("refs/"),
            "leak: {text}"
        );
        assert_eq!(hidden.failed.len(), 1, "{hidden:?}");
        assert_eq!(
            hidden.failed[0],
            "transient: git fetch failed (exit 128): a requested ref is not on the remote"
        );
        assert_eq!(
            hidden.row.last_error.as_deref(),
            Some(hidden.failed[0].as_str())
        );
        assert_eq!(hidden.row.consecutive_failures, 1);
        assert_eq!(hidden, absent, "attempts {attempts}");
    }
}

/// Index-lag port, item C: the store's ref state (read by the serve
/// role's pending view, TM-G10) holds branches and tags only, so a host
/// ref outside them (`refs/meta/*`, `refs/changes/*`, `refs/notes/*`,
/// `refs/pull/*`) can never show as a ref that is "not indexed yet". The
/// advertisement asks for branches and tags only, the policy drops any
/// other name as `host_internal` before selection, and `commit_reconcile`
/// is the only production writer of `ref_tip`.
#[test]
fn non_branch_refs_never_reach_the_stored_ref_state() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    let main = r.advance("refs/heads/main");
    r.set("refs/tags/v1", &main);
    for n in [
        "refs/meta/config",
        "refs/changes/01/1/1",
        "refs/notes/commits",
        "refs/pull/1/head",
    ] {
        r.set(n, &main);
    }
    let mut fx = Fx::open(d.path());
    fx.changes(UnixMillis(10));
    let state = fx.store.ref_state().unwrap();
    let rs = &state[&fx.key];
    assert_eq!(
        rs.tips.keys().map(String::as_str).collect::<Vec<_>>(),
        ["refs/heads/main", "refs/tags/v1"]
    );
    for (n, reason) in &rs.dropped {
        assert!(
            !(n.starts_with("refs/heads/") || n.starts_with("refs/tags/")),
            "{n}"
        );
        assert_eq!(*reason, DropReason::HostInternal, "{n}");
    }
    check_invariants(&fx.store, &fx.key);
}

/// A tag of a tree is never stored as a tip (the indexer reads commits).
#[test]
fn non_commit_tags_are_dropped() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    let main = r.advance("refs/heads/main");
    let mut c = lanternfish_core::git::git_cmd(&r.dir);
    c.args(["rev-parse", &format!("{main}^{{tree}}")]);
    let tree = String::from_utf8(c.output().unwrap().stdout).unwrap();
    r.annotated_tag("refs/tags/tree", tree.trim());
    let mut fx = Fx::open(d.path());
    let ch = fx.changes(UnixMillis(10));
    assert_eq!(
        by_ref(&ch).into_keys().collect::<Vec<_>>(),
        ["refs/heads/main"]
    );
    let dropped = fx.store.dropped_refs(&fx.key).unwrap();
    assert!(dropped.contains(&("refs/tags/tree".into(), DropReason::NotCommit)));
    check_invariants(&fx.store, &fx.key);
}

/// `refs/heads/a` replaced by `refs/heads/a/b` (a directory/file conflict
/// in the mirror) still converges.
#[test]
fn directory_file_rename_converges() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let a = r.advance("refs/heads/a");
    let mut fx = Fx::open(d.path());
    fx.changes(UnixMillis(10));
    r.delete("refs/heads/a");
    r.set("refs/heads/a/b", &a);
    let ch = fx.changes(UnixMillis(20));
    let got = by_ref(&ch);
    assert_eq!(got["refs/heads/a"], (Some(a.as_str()), None));
    assert_eq!(got["refs/heads/a/b"], (None, Some(a.as_str())));
    assert_eq!(fx.stored(), r.refs());
    check_invariants(&fx.store, &fx.key);
}

#[test]
fn over_cap_quarantines_without_moving_tips() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    fx.fetcher.cfg.max_mirror_bytes = 1;
    let out = fx.run(UnixMillis(10));
    assert!(matches!(out, Outcome::Quarantined { .. }), "{out:?}");
    assert!(fx.stored().is_empty());
    let dropped = fx.store.dropped_refs(&fx.key).unwrap();
    assert_eq!(
        dropped,
        vec![("refs/heads/main".into(), DropReason::RepoCap)]
    );
    assert!(matches!(
        fx.run(UnixMillis(20)),
        Outcome::Skipped {
            state: RepoState::Quarantined
        }
    ));
}

/// R75: a fetch killed at its deadline, stall or cap leaves
/// `objects/pack/tmp_pack_*` (and, without fsck, `objects/<xx>/tmp_obj_*`).
/// They are not objects: once stale they are removed before the next fetch
/// counts a byte, so they never push a mirror near its cap over it.
#[test]
fn stale_temp_files_of_a_killed_fetch_never_quarantine() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    fx.fetcher.cfg.stale_lock_age = Duration::ZERO;
    fx.changes(UnixMillis(10));
    let objects = fx.mirror().join("objects");
    // Room for the next commit, not for the dead files.
    fx.fetcher.cfg.max_mirror_bytes = lanternfish_corpus::mirror::dir_size(&objects) + (256 << 10);
    let junk = vec![7u8; 1 << 20];
    let tmp_pack = objects.join("pack/tmp_pack_Ab12Cd");
    let tmp_idx = objects.join("pack/tmp_idx_Ef34Gh");
    let tmp_obj = objects.join("ab/tmp_obj_Ij56Kl");
    std::fs::create_dir_all(objects.join("ab")).unwrap();
    for p in [&tmp_pack, &tmp_idx, &tmp_obj] {
        std::fs::write(p, &junk).unwrap();
    }
    let tip = r.advance("refs/heads/main");
    let out = fx.run(UnixMillis(20));
    assert!(!matches!(out, Outcome::Quarantined { .. }), "{out:?}");
    assert_eq!(fx.stored()["refs/heads/main"], tip);
    for p in [&tmp_pack, &tmp_idx, &tmp_obj] {
        assert!(!p.exists(), "{}", p.display());
    }
    check_invariants(&fx.store, &fx.key);
}

/// R75: removing a killed fetch's own temporary pack never turns a real
/// over-cap into a retry. The watchdog kills a transfer that alone is over
/// the cap; the repo is quarantined, and the dead pack is gone.
#[test]
fn a_transfer_killed_over_the_cap_still_quarantines_and_leaves_no_temp_pack() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    fx.fetcher.cfg.stale_lock_age = Duration::ZERO;
    fx.changes(UnixMillis(10));
    let objects = fx.mirror().join("objects");
    fx.fetcher.cfg.max_mirror_bytes = lanternfish_corpus::mirror::dir_size(&objects) + (1 << 20);
    let c = big_commit(&r, 48 << 20, 75);
    r.set("refs/heads/main", &c);
    let out = fx.run(UnixMillis(20));
    // Killed mid-transfer (the watchdog's reason), not seen after git exits.
    assert!(
        matches!(&out, Outcome::Quarantined { reason } if reason.contains("during fetch")),
        "{out:?}"
    );
    let left: Vec<_> = std::fs::read_dir(objects.join("pack"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("tmp_"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    assert_eq!(
        lanternfish_corpus::mirror::fetch_temp_bytes(&fx.mirror()),
        0
    );
}

/// A pusher racing the reconciler: every commit is consistent, and once
/// the pusher stops one more reconcile converges to the remote.
#[test]
fn racing_pusher_converges() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        let pusher = s.spawn(|| push_loop(&r, &stop, 7));
        let mut n = 0;
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_millis(1500) {
            n += 1;
            match fx.run_with(None, None, UnixMillis(10 + n)) {
                Ok(_) => {}
                // A ref deleted between advertise and fetch fails the
                // fetch twice in a row now and then; nothing moved.
                Err(ReconcileError::Host(HostError::Transient { .. })) => {}
                Err(e) => panic!("{e}"),
            }
            check_invariants(&fx.store, &fx.key);
        }
        stop.store(true, Ordering::SeqCst);
        pusher.join().unwrap();
    });
    fx.run(UnixMillis(1_000_000));
    let events = check_invariants(&fx.store, &fx.key);
    assert!(events > 3, "the race produced events ({events})");
    assert_eq!(fx.stored(), r.refs());
}

/// Random pushes: advance, force to a new root, create, delete (a few, so
/// the delete guard rarely engages), annotated tags.
fn push_loop(r: &Remote, stop: &AtomicBool, seed: u64) -> usize {
    use rand::{Rng, SeedableRng};
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(seed);
    let mut n = 0;
    while !stop.load(Ordering::SeqCst) {
        let b = format!("refs/heads/b{}", rng.random_range(0..6));
        match rng.random_range(0..10) {
            0..=4 => {
                r.advance(&b);
            }
            5 => {
                let c = r.commit(None);
                r.set(&b, &c);
            }
            6 => {
                if r.tip(&b).is_some() {
                    r.delete(&b);
                }
            }
            7 => {
                if let Some(main) = r.tip("refs/heads/main") {
                    r.annotated_tag(&format!("refs/tags/t{}", rng.random_range(0..3)), &main);
                }
            }
            _ => {
                r.advance("refs/heads/main");
            }
        }
        n += 1;
        std::thread::sleep(Duration::from_millis(rng.random_range(1..15)));
    }
    n
}

// ---- kill -9 ----------------------------------------------------------------

const KILL_DIR: &str = "LANTERNFISH_SCM_RECONCILE_KILL_DIR";
const KILL_AT: &str = "LANTERNFISH_SCM_RECONCILE_KILL_AT";

/// SIGKILL this process through kill(2), never a `kill` binary from `PATH`
/// (TM-G9; the slim Linux builder has none). A failed call panics, so the
/// child exits without signal 9 and the parent's assertion names it,
/// instead of the child waiting for ever.
fn sigkill_self() -> ! {
    // SAFETY: kill(2) and getpid(2) take and return plain integers and
    // touch no memory.
    #[allow(unsafe_code)]
    let r = unsafe { libc::kill(libc::getpid(), libc::SIGKILL) };
    let err = std::io::Error::last_os_error();
    assert_eq!(r, 0, "kill(getpid(), SIGKILL) failed: {err}");
    // A SIGKILL sent to oneself is delivered before kill(2) returns.
    panic!("kill(getpid(), SIGKILL) returned 0 but the process still runs");
}

/// Child side of `sigkill_mid_reconcile_converges`: reconciles in a loop
/// until killed, or SIGKILLs itself at the step named by `KILL_AT`.
#[test]
#[ignore = "child process for the reconcile kill test"]
fn reconcile_kill_child() {
    let Ok(dir) = std::env::var(KILL_DIR) else {
        return;
    };
    let at: Option<usize> = std::env::var(KILL_AT).ok().and_then(|s| s.parse().ok());
    let mut fx = Fx::open(Path::new(&dir));
    // Lock files a killed run's orphans left are cleared, not waited on.
    fx.fetcher.cfg.stale_lock_age = Duration::from_millis(200);
    let hook = move |s: Step| {
        if at == Some(s as usize) {
            sigkill_self();
        }
    };
    loop {
        let _ = fx.run_with(None, Some(&hook), UnixMillis::now());
    }
}

fn spawn_child(dir: &Path, at: Option<Step>) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "reconcile::tests::reconcile_kill_child",
        "--ignored",
        "--test-threads=1",
    ])
    .env(KILL_DIR, dir)
    .stdout(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    // Its own process group, so a kill takes its git children too.
    .process_group(0);
    if let Some(s) = at {
        cmd.env(KILL_AT, (s as usize).to_string());
    }
    cmd.spawn().unwrap()
}

fn kill_group(child: &mut std::process::Child) {
    // kill(2) on the group, no `kill` binary from PATH (TM-G9).
    assert!(
        crate::gitx::signal_group(child.id()),
        "process-group kill failed"
    );
    let status = child.wait().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(9), "{status:?}");
}

/// S6 / P7 exit: SIGKILL the reconciler at every step boundary and at 24
/// random times while a pusher races it. After every kill the store is
/// consistent (no torn tips, outbox replays to the tips, no generation
/// gaps), and once pushes stop, one clean reconcile converges.
#[test]
fn sigkill_mid_reconcile_converges() {
    use rand::{Rng, SeedableRng};
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    for i in 0..4 {
        r.advance(&format!("refs/heads/b{i}"));
    }
    let key = Fx::open(d.path()).key.clone();
    let reopen = || Store::open(&crate::store::default_path(&d.path().join("state"))).unwrap();
    let clean_run = || {
        let mut fx = Fx::open(d.path());
        fx.fetcher.cfg.stale_lock_age = Duration::ZERO;
        fx.run(UnixMillis::now());
    };
    // Start from stored tips, so every round has stored refs to move and
    // delete (an empty store makes the local-delete round trivial).
    clean_run();
    assert_eq!(reopen().ref_tips(&key).unwrap().len(), 5);
    let mut kills = 0;

    // Deterministic: die at each boundary, with work pending each time.
    for step in Step::ALL {
        if step == Step::LocalDeleted {
            // b3 must be stored and then deleted remotely, so the kill
            // lands with the mirror ref gone and the store still holding
            // it (design §6.5: the next run re-deletes it).
            if r.tip("refs/heads/b3").is_none() {
                r.advance("refs/heads/b3");
            }
            clean_run();
            assert!(
                reopen()
                    .ref_tips(&key)
                    .unwrap()
                    .contains_key("refs/heads/b3")
            );
        }
        r.advance("refs/heads/main");
        r.advance("refs/heads/b1");
        let c = r.commit(None);
        r.set("refs/heads/b2", &c);
        if step == Step::LocalDeleted || r.tip("refs/heads/b3").is_some() {
            r.delete("refs/heads/b3");
        } else {
            r.advance("refs/heads/b3");
        }
        let mut child = spawn_child(d.path(), Some(step));
        let status = child.wait().unwrap();
        {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(status.signal(), Some(9), "child at {step:?}: {status:?}");
        }
        kills += 1;
        check_invariants(&reopen(), &key);
        if step == Step::LocalDeleted {
            // The scenario was really hit: deleted locally, still stored.
            let s = reopen();
            assert!(s.ref_tips(&key).unwrap().contains_key("refs/heads/b3"));
            let mirror = s.repo(&key).unwrap().unwrap().mirror_path.unwrap();
            let local = Fx::open(d.path())
                .fetcher
                .local_tips(&MirrorHandle { dir: mirror })
                .unwrap();
            assert!(!local.contains_key("refs/heads/b3"), "{local:?}");
        }
        if step == Step::Committed {
            // Killed after the commit: the tips moved.
            assert_eq!(
                reopen()
                    .ref_tips(&key)
                    .unwrap()
                    .into_iter()
                    .map(|(n, t)| (n, t.oid.as_str().to_string()))
                    .collect::<BTreeMap<_, _>>(),
                r.refs()
            );
        }
    }

    // Random: kill the process group mid-run, with a pusher racing it.
    let mut rng = rand_chacha::ChaCha8Rng::seed_from_u64(42);
    let before_random = check_invariants(&reopen(), &key);
    let mut last_events = before_random;
    let stop = AtomicBool::new(false);
    // Sets `stop` when dropped: on a failed assertion below too, so that
    // the scope's join of the pusher ends and the test fails with its
    // message instead of hanging.
    struct StopOnDrop<'a>(&'a AtomicBool);
    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    std::thread::scope(|s| {
        let _stop_on_drop = StopOnDrop(&stop);
        let pusher = s.spawn(|| push_loop(&r, &stop, 9));
        for _ in 0..24 {
            let mut child = spawn_child(d.path(), None);
            std::thread::sleep(Duration::from_millis(rng.random_range(40..260)));
            kill_group(&mut child);
            kills += 1;
            let n = check_invariants(&reopen(), &key);
            assert!(n >= last_events, "events never disappear");
            last_events = n;
        }
        // R66: on a loaded machine a child can be killed before it ever
        // commits. Only while nothing has committed, more kills with a
        // doubling delay (520 ms up to 2 s, at most 12: about 22 s); none
        // when the 24 above committed something. No rng: the seeded delays
        // above stay the same.
        let mut wait_ms = 260;
        for _ in 0..12 {
            if last_events > before_random {
                break;
            }
            wait_ms = (wait_ms * 2).min(2_000);
            let mut child = spawn_child(d.path(), None);
            std::thread::sleep(Duration::from_millis(wait_ms));
            kill_group(&mut child);
            kills += 1;
            let n = check_invariants(&reopen(), &key);
            assert!(n >= last_events, "events never disappear");
            last_events = n;
        }
        stop.store(true, Ordering::SeqCst);
        pusher.join().unwrap();
    });
    assert!(kills >= 20);
    assert!(
        last_events > before_random,
        "the killed children committed nothing ({last_events})"
    );

    // Converge: past any held delete's confirm gap; orphaned lock files
    // (from a git killed mid-update) are cleared.
    let mut fx = Fx::open(d.path());
    fx.fetcher.cfg.stale_lock_age = Duration::ZERO;
    let later = UnixMillis(UnixMillis::now().0 + 3_600_000);
    fx.run(later);
    fx.run(UnixMillis(later.0 + 3_600_000));
    let events = check_invariants(&fx.store, &fx.key);
    assert_eq!(fx.stored(), r.refs(), "converged to the remote");
    let local = fx
        .fetcher
        .local_tips(&MirrorHandle { dir: fx.mirror() })
        .unwrap();
    assert_eq!(
        local.keys().collect::<Vec<_>>(),
        fx.stored().keys().collect::<Vec<_>>()
    );
    eprintln!("reconcile kill test: {kills} kills, {events} ref events");
}

fn repo_events(s: &Store) -> Vec<RepoEvent> {
    s.pending_outbox(10_000)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e {
            OutboxEvent::Repo { event, .. } => Some(event),
            _ => None,
        })
        .collect()
}

/// An inventory sweep that commits while a reconcile is fetching (rename,
/// visibility narrowing) survives the reconcile: the default-branch fill
/// is a compare-and-set of that one column, committed with the tips, and
/// emits no spurious rename or visibility event.
#[test]
fn concurrent_inventory_change_survives_the_reconcile() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    let mut public = meta_of(&fx.store.repo(&fx.key).unwrap().unwrap());
    public.visibility = Visibility::Public;
    fx.store.upsert_repo(&public, UnixMillis(2)).unwrap();
    let before = repo_events(&fx.store).len();
    let path = crate::store::default_path(&d.path().join("state"));
    let mut narrowed = public.clone();
    narrowed.visibility = Visibility::Private;
    narrowed.repo_id = "plain/renamed".into();
    let hook = move |s: Step| {
        if s == Step::Fetched {
            let mut other = Store::open(&path).unwrap();
            other.upsert_repo(&narrowed, UnixMillis(3)).unwrap();
        }
    };
    match fx.run_with(None, Some(&hook), UnixMillis(4)).unwrap() {
        Outcome::Committed { .. } => {}
        o => panic!("{o:?}"),
    }
    let rec = fx.store.repo(&fx.key).unwrap().unwrap();
    assert_eq!(rec.repo_id, "plain/renamed");
    assert_eq!(rec.visibility, Visibility::Private);
    assert_eq!(rec.perm_state, crate::store::PermState::Pending);
    assert_eq!(rec.default_branch.as_deref(), Some("refs/heads/main"));
    let evs: Vec<RepoEvent> = repo_events(&fx.store).split_off(before);
    assert_eq!(evs.len(), 3, "{evs:?}");
    assert!(matches!(&evs[0], RepoEvent::Renamed { to, .. } if to == "plain/renamed"));
    assert!(matches!(
        &evs[1],
        RepoEvent::VisibilityChanged {
            to: Visibility::Private,
            ..
        }
    ));
    assert!(matches!(
        &evs[2],
        RepoEvent::DefaultBranchChanged { from: None, to: Some(b), .. } if b == "refs/heads/main"
    ));
}

/// A configured plain-git default that differs from the remote HEAD is
/// not fought over: inventory and the reconciler agree every cycle.
#[test]
fn configured_default_branch_is_not_overwritten_by_head() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    r.advance("refs/heads/release");
    let mut fx = Fx::open(d.path());
    fx.host = PlainGitHost::new(
        host_id(),
        vec![PlainGitRepo {
            repo_id: "plain/remote".into(),
            url: format!("file://{}", remote_dir(d.path()).display()),
            default_branch: Some("refs/heads/release".into()),
            visibility: Visibility::Private,
        }],
        opts(&d.path().join("tmp")),
    )
    .unwrap();
    sync_inventory(&mut fx.store, &fx.host, UnixMillis(2)).unwrap();
    let before = repo_events(&fx.store).len();
    for i in 0..3 {
        fx.run(UnixMillis(10 + i));
        sync_inventory(&mut fx.store, &fx.host, UnixMillis(20 + i)).unwrap();
    }
    let rec = fx.store.repo(&fx.key).unwrap().unwrap();
    assert_eq!(rec.default_branch.as_deref(), Some("refs/heads/release"));
    let evs: Vec<RepoEvent> = repo_events(&fx.store).split_off(before);
    assert!(evs.is_empty(), "{evs:?}");

    // With no configured default, HEAD is followed (one event per move).
    let d2 = tempfile::tempdir().unwrap();
    let r2 = Remote::init(&remote_dir(d2.path()));
    r2.advance("refs/heads/main");
    r2.advance("refs/heads/next");
    let mut fx2 = Fx::open(d2.path());
    fx2.run(UnixMillis(10));
    let mut c = lanternfish_core::git::git_cmd(&remote_dir(d2.path()));
    c.args(["symbolic-ref", "HEAD", "refs/heads/next"]);
    assert!(c.status().unwrap().success());
    let before = repo_events(&fx2.store).len();
    fx2.run(UnixMillis(11));
    sync_inventory(&mut fx2.store, &fx2.host, UnixMillis(12)).unwrap();
    fx2.run(UnixMillis(13));
    let rec = fx2.store.repo(&fx2.key).unwrap().unwrap();
    assert_eq!(rec.default_branch.as_deref(), Some("refs/heads/next"));
    let evs: Vec<RepoEvent> = repo_events(&fx2.store).split_off(before);
    assert_eq!(evs.len(), 1, "{evs:?}");
}

const DAY_S: i64 = 86_400;

fn counting(fx: &Fx) -> Counting<'_> {
    Counting {
        inner: &fx.fetcher,
        fetches: Mutex::new(Vec::new()),
    }
}

/// `max_refs` keeps the default branch and then the newest tips (design
/// §10.2 "ties: default, then newest"), not the first names: the first run
/// fetches the candidates, reads their times and settles the cut; the
/// dropped refs keep no local ref, and the next poll does not refetch them
/// to learn their times again.
#[test]
fn max_refs_keeps_the_newest_tips() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    let t0 = 1_700_000_000;
    for (name, age_days) in [
        ("refs/heads/main", 50),
        ("refs/heads/aaa-2019", 900),
        ("refs/heads/bbb-old", 400),
        ("refs/heads/mid", 10),
        ("refs/heads/zz-hotfix", 1),
    ] {
        let c = r.commit_dated(t0 - age_days * DAY_S);
        r.set(name, &c);
    }
    let mut fx = Fx::open(d.path());
    fx.policy = testkit::policy(r#"{"default":{"refs":{"max_refs":3}}}"#);
    let now = UnixMillis(t0 * 1000);
    {
        let c = counting(&fx);
        let mut fx2 = Fx::open(d.path());
        fx2.policy = testkit::policy(r#"{"default":{"refs":{"max_refs":3}}}"#);
        fx2.run_with(Some(&c), None, now).unwrap();
        assert_eq!(c.fetches.lock().unwrap().len(), 1);
    }
    assert_eq!(
        fx.stored().into_keys().collect::<Vec<_>>(),
        ["refs/heads/main", "refs/heads/mid", "refs/heads/zz-hotfix"]
    );
    let dropped = fx.store.dropped_refs(&fx.key).unwrap();
    assert_eq!(
        dropped,
        [
            ("refs/heads/aaa-2019".to_string(), DropReason::RefCap),
            ("refs/heads/bbb-old".to_string(), DropReason::RefCap),
        ]
    );
    let local = fx
        .fetcher
        .local_tips(&MirrorHandle { dir: fx.mirror() })
        .unwrap();
    assert_eq!(local.len(), 3, "dropped refs keep no local ref: {local:?}");
    // The next poll fetches nothing and changes nothing.
    let c = counting(&fx);
    let mut fx2 = Fx::open(d.path());
    fx2.policy = testkit::policy(r#"{"default":{"refs":{"max_refs":3}}}"#);
    match fx2
        .run_with(Some(&c), None, UnixMillis(now.0 + 60_000))
        .unwrap()
    {
        Outcome::Committed { changes, .. } => assert!(changes.is_empty(), "{changes:?}"),
        o => panic!("{o:?}"),
    }
    assert!(c.fetches.lock().unwrap().is_empty(), "{:?}", c.fetches);
    // A push to an old branch makes it the newest: it displaces `mid`.
    let c2 = r.commit_dated(t0 + 60);
    r.set("refs/heads/aaa-2019", &c2);
    let mut fx3 = Fx::open(d.path());
    fx3.policy = testkit::policy(r#"{"default":{"refs":{"max_refs":3}}}"#);
    fx3.run(UnixMillis(now.0 + 120_000));
    assert_eq!(
        fx3.stored().into_keys().collect::<Vec<_>>(),
        [
            "refs/heads/aaa-2019",
            "refs/heads/main",
            "refs/heads/zz-hotfix"
        ]
    );
    check_invariants(&fx3.store, &fx3.key);
}

/// `active_within` drops branches whose tip is older than the window (it
/// used to drop nothing, as no time was ever known), keeps the default
/// branch, and does not refetch the inactive ones on the next poll.
#[test]
fn active_within_drops_inactive_branches() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    let t0 = 1_700_000_000;
    for (name, age_days) in [
        ("refs/heads/main", 400),
        ("refs/heads/fresh", 3),
        ("refs/heads/stale", 90),
    ] {
        let c = r.commit_dated(t0 - age_days * DAY_S);
        r.set(name, &c);
    }
    let pol = r#"{"default":{"refs":{"active_within":"30d"}}}"#;
    let mut fx = Fx::open(d.path());
    fx.policy = testkit::policy(pol);
    let now = UnixMillis(t0 * 1000);
    fx.run(now);
    assert_eq!(
        fx.stored().into_keys().collect::<Vec<_>>(),
        ["refs/heads/fresh", "refs/heads/main"]
    );
    assert_eq!(
        fx.store.dropped_refs(&fx.key).unwrap(),
        [("refs/heads/stale".to_string(), DropReason::Inactive)]
    );
    let c = counting(&fx);
    let mut fx2 = Fx::open(d.path());
    fx2.policy = testkit::policy(pol);
    fx2.run_with(Some(&c), None, UnixMillis(now.0 + 60_000))
        .unwrap();
    assert!(c.fetches.lock().unwrap().is_empty(), "{:?}", c.fetches);
}

struct Prs(Option<Vec<String>>);
impl PrSources for Prs {
    fn open_pr_sources(&self, _r: &RepoMeta) -> Result<Option<Vec<String>>, HostError> {
        Ok(self.0.clone())
    }
}

/// `open_pr_sources` indexes the source branches the provider names; with
/// no provider (unknown), stored branches are kept instead of being
/// deleted as not included.
#[test]
fn open_pr_sources_are_indexed_and_held_when_unknown() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    r.advance("refs/heads/feature");
    r.advance("refs/heads/other");
    let pol = r#"{"default":{"refs":{"include":["@default"],"open_pr_sources":true}}}"#;
    let mut fx = Fx::open(d.path());
    fx.policy = testkit::policy(pol);
    fx.prs = Some(Box::new(Prs(Some(vec!["refs/heads/feature".into()]))));
    fx.run(UnixMillis(10));
    assert_eq!(
        fx.stored().into_keys().collect::<Vec<_>>(),
        ["refs/heads/feature", "refs/heads/main"]
    );
    assert!(
        fx.store
            .dropped_refs(&fx.key)
            .unwrap()
            .contains(&("refs/heads/other".to_string(), DropReason::NotIncluded))
    );
    // Unknown now: `feature` is held (and follows pushes), not deleted.
    let f2 = r.advance("refs/heads/feature");
    fx.prs = Some(Box::new(Prs(None)));
    fx.run(UnixMillis(20));
    assert_eq!(fx.stored()["refs/heads/feature"], f2);
    assert!(!fx.stored().contains_key("refs/heads/other"));
    fx.prs = None;
    fx.run(UnixMillis(30));
    assert!(fx.stored().contains_key("refs/heads/feature"));
    // Known again and closed: dropped.
    fx.prs = Some(Box::new(Prs(Some(vec![]))));
    fx.run(UnixMillis(40));
    assert_eq!(
        fx.stored().into_keys().collect::<Vec<_>>(),
        ["refs/heads/main"]
    );
    check_invariants(&fx.store, &fx.key);
}

/// A tag naming a non-commit is fetched once; later polls with the same
/// oid do not fetch it again (it used to cost a fetch on every poll).
#[test]
fn non_commit_tags_are_not_refetched() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    let main = r.advance("refs/heads/main");
    let mut c = lanternfish_core::git::git_cmd(&r.dir);
    c.args(["rev-parse", &format!("{main}^{{tree}}")]);
    let tree = String::from_utf8(c.output().unwrap().stdout).unwrap();
    r.annotated_tag("refs/tags/tree", tree.trim());
    let mut fx = Fx::open(d.path());
    fx.run(UnixMillis(10));
    for i in 0..2 {
        let c = counting(&fx);
        let mut fx2 = Fx::open(d.path());
        fx2.run_with(Some(&c), None, UnixMillis(20 + i)).unwrap();
        assert!(c.fetches.lock().unwrap().is_empty(), "{:?}", c.fetches);
    }
    assert!(
        fx.store
            .dropped_refs(&fx.key)
            .unwrap()
            .contains(&("refs/tags/tree".into(), DropReason::NotCommit))
    );
}

// ---- per-repo git credential (`scm-github.md` §5.5, OD1) --------------------

/// Delegates to the plain-git host, but answers `git_cred_for` with a
/// sentinel (or an error) and counts the calls.
struct PerRepoCred<'a> {
    inner: &'a PlainGitHost,
    answer: Result<Option<GitCred>, HostError>,
    calls: Mutex<usize>,
    /// When set, the host skips the repo for this unrecorded cause.
    skip: Option<crate::store::SyncHoldCause>,
    /// R83: `GetRepo` on bucket `rest` and git on bucket `git`, so a test
    /// can meter them apart ([`split_budget`]).
    split_cost: bool,
}

impl CodeHost for PerRepoCred<'_> {
    fn id(&self) -> &crate::model::HostId {
        self.inner.id()
    }
    fn caps(&self) -> &crate::caps::HostCaps {
        self.inner.caps()
    }
    fn cost(&self, op: &Op) -> crate::cost::Cost {
        match op {
            Op::GetRepo if self.split_cost => crate::cost::Cost::one("rest", 1.0),
            Op::Advertise | Op::Fetch if self.split_cost => crate::cost::Cost::one("git", 1.0),
            _ => self.inner.cost(op),
        }
    }
    fn list_repos<'b>(
        &'b self,
        id: &'b Identity,
        page: Option<crate::host::PageToken>,
    ) -> crate::host::BoxFut<'b, Result<crate::host::Page<RepoMeta>, HostError>> {
        self.inner.list_repos(id, page)
    }
    fn get_repo<'b>(
        &'b self,
        id: &'b Identity,
        key: &'b crate::model::HostRepoId,
    ) -> crate::host::BoxFut<'b, Result<RepoMeta, HostError>> {
        self.inner.get_repo(id, key)
    }
    fn list_prs<'b>(
        &'b self,
        id: &'b Identity,
        repo: &'b crate::model::HostRepoId,
        since: Option<crate::host::Watermark>,
    ) -> crate::host::BoxFut<'b, Result<crate::host::Page<crate::host::PrMeta>, HostError>> {
        self.inner.list_prs(id, repo, since)
    }
    fn git_remote(&self, repo: &RepoMeta, id: &Identity) -> Result<GitRemote, HostError> {
        self.inner.git_remote(repo, id)
    }
    fn skip_reconcile(&self, repo: &RepoMeta) -> bool {
        self.skip.is_some() || self.inner.skip_reconcile(repo)
    }
    fn skip_cause(&self, _repo: &RepoMeta) -> Option<crate::store::SyncHoldCause> {
        self.skip
    }
    fn git_cred_for(&self, _repo: &RepoMeta, _id: &Identity) -> Result<Option<GitCred>, HostError> {
        *self.calls.lock().unwrap() += 1;
        self.answer.clone()
    }
    fn subscribe<'b>(
        &'b self,
        id: &'b Identity,
        scope: &'b crate::host::SubScope,
        target: &'b crate::host::ReceiverTarget,
    ) -> crate::host::BoxFut<'b, Result<crate::host::Subscription, HostError>> {
        self.inner.subscribe(id, scope, target)
    }
    fn subscription_health<'b>(
        &'b self,
        id: &'b Identity,
        sub: &'b crate::host::Subscription,
    ) -> crate::host::BoxFut<'b, Result<crate::host::SubHealth, HostError>> {
        self.inner.subscription_health(id, sub)
    }
    fn parse_hint(&self, d: &crate::host::Delivery) -> Vec<crate::host::Hint> {
        self.inner.parse_hint(d)
    }
    fn sync_perms_repo<'b>(
        &'b self,
        id: &'b Identity,
        repo: &'b crate::model::HostRepoId,
    ) -> crate::host::BoxFut<'b, Result<crate::model::PermSnapshot, HostError>> {
        self.inner.sync_perms_repo(id, repo)
    }
    fn sync_perms_user<'b>(
        &'b self,
        user: &'b crate::host::UserCredHandle,
    ) -> crate::host::BoxFut<'b, Result<crate::model::PermSnapshot, HostError>> {
        self.inner.sync_perms_user(user)
    }
    fn expand_group<'b>(
        &'b self,
        id: &'b Identity,
        g: &'b crate::model::HostGroup,
    ) -> crate::host::BoxFut<'b, Result<crate::host::GroupSnapshot, HostError>> {
        self.inner.expand_group(id, g)
    }
    fn check_ref_access<'b>(
        &'b self,
        id: &'b Identity,
        a: &'b crate::model::HostAccount,
        r: &'b crate::model::HostRepoId,
        n: &'b str,
    ) -> crate::host::BoxFut<'b, Result<crate::host::RefAccess, HostError>> {
        self.inner.check_ref_access(id, a, r, n)
    }
    fn validate_credential<'b>(
        &'b self,
        c: &'b crate::cred::CredentialRecord,
    ) -> crate::host::BoxFut<'b, Result<crate::cred::CredentialReport, HostError>> {
        self.inner.validate_credential(c)
    }
}

/// The same plain-git host `Fx::open` builds (a second instance, so a test
/// can hold it while `Fx` is borrowed mutably).
fn plain_host(root: &Path) -> PlainGitHost {
    PlainGitHost::new(
        host_id(),
        vec![PlainGitRepo {
            repo_id: "plain/remote".into(),
            url: format!("file://{}", remote_dir(root).display()),
            default_branch: None,
            visibility: Visibility::Private,
        }],
        opts(&root.join("tmp")),
    )
    .unwrap()
}

fn auth_of(c: &GitCred) -> Option<String> {
    c.authorization.as_ref().map(|s| s.expose().to_string())
}

/// Records the credential each advertisement was given, then advertises
/// without it (the `file://` remote needs none).
struct RecordingAdv<'a> {
    inner: &'a GitAdvertiser,
    seen: Mutex<Vec<Option<String>>>,
}

impl Advertiser for RecordingAdv<'_> {
    fn advertise(
        &self,
        remote: &GitRemote,
        cred: &GitCred,
        known: &std::sync::Arc<BTreeSet<String>>,
    ) -> Result<Advertisement, HostError> {
        self.seen.lock().unwrap().push(auth_of(cred));
        self.inner.advertise(remote, &GitCred::none(), known)
    }
}

/// Records the credential each fetch was given.
struct RecordingFetch<'a> {
    inner: &'a dyn RefFetcher,
    seen: Mutex<Vec<Option<String>>>,
}

impl RefFetcher for RecordingFetch<'_> {
    fn ensure_mirror(&self, key: &RepoKey) -> Result<MirrorHandle, HostError> {
        self.inner.ensure_mirror(key)
    }
    fn lock(&self, m: &MirrorHandle) -> Result<MirrorLock, HostError> {
        self.inner.lock(m)
    }
    fn local_tips(&self, m: &MirrorHandle) -> Result<BTreeMap<String, LocalTip>, HostError> {
        self.inner.local_tips(m)
    }
    fn fetch_refs(
        &self,
        m: &MirrorHandle,
        url: &str,
        refs: &[String],
        cred: &GitCred,
        max_bytes: u64,
    ) -> Result<FetchOutcome, HostError> {
        self.seen.lock().unwrap().push(auth_of(cred));
        self.inner
            .fetch_refs(m, url, refs, &GitCred::none(), max_bytes)
    }
    fn delete_local_refs(&self, m: &MirrorHandle, refs: &[String]) -> Result<(), HostError> {
        self.inner.delete_local_refs(m, refs)
    }
    fn ensure_lossless_refs(&self, m: &MirrorHandle) -> Result<bool, HostError> {
        self.inner.ensure_lossless_refs(m)
    }
}

/// Runs one reconcile with `host`, the loop credential `Bearer loop`, and
/// recording advertiser and fetcher. Returns the outcome and what each
/// step was given.
#[allow(clippy::type_complexity)]
fn run_cred(
    fx: &mut Fx,
    host: &dyn CodeHost,
    now: UnixMillis,
) -> (
    Result<Outcome, ReconcileError>,
    Vec<Option<String>>,
    Vec<Option<String>>,
) {
    let adv = RecordingAdv {
        inner: &fx.adv,
        seen: Mutex::new(Vec::new()),
    };
    let fetch = RecordingFetch {
        inner: &fx.fetcher,
        seen: Mutex::new(Vec::new()),
    };
    let r = Reconciler {
        host,
        identity: &fx.ident,
        policy: &fx.policy,
        advertiser: &adv,
        fetcher: &fetch,
        cred: GitCred {
            authorization: Some(crate::cred::Secret::for_test("Bearer loop")),
        },
        cfg: fx.cfg,
        hook: None,
        pr_sources: None,
        location: None,
    };
    let out = r.reconcile(
        &mut fx.store,
        &mut fx.budget,
        &fx.key,
        ChangeCause::Poll,
        Tier::WarmCold,
        now,
        &mut |_| None,
    );
    (
        out,
        adv.seen.into_inner().unwrap(),
        fetch.seen.into_inner().unwrap(),
    )
}

/// The defaulted `git_cred_for` answers `None` for the existing adapters,
/// so the loop's static credential is used, unchanged, for both steps.
#[test]
fn git_cred_for_defaults_to_the_loop_credential() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    let meta = fx.host.metas()[0].clone();
    assert!(fx.host.git_cred_for(&meta, &fx.ident).unwrap().is_none());
    let fake = crate::host::testing::FakeHost::new(1);
    assert!(
        fake.git_cred_for(&fake.repos[0], &fx.ident)
            .unwrap()
            .is_none()
    );
    let host = plain_host(d.path());
    let (out, adv, fetch) = run_cred(&mut fx, &host, UnixMillis(10));
    assert!(matches!(out.unwrap(), Outcome::Committed { .. }));
    assert_eq!(adv, vec![Some("Bearer loop".to_string())]);
    assert_eq!(fetch, vec![Some("Bearer loop".to_string())]);
}

/// A host's per-repo credential is asked once per attempt and is the one
/// both the advertisement and the fetch receive; an error from it fails
/// the reconcile before any git process runs, and moves nothing.
#[test]
fn git_cred_for_is_used_for_advertise_and_fetch() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    let plain = plain_host(d.path());
    let host = PerRepoCred {
        inner: &plain,
        answer: Ok(Some(GitCred {
            authorization: Some(crate::cred::Secret::for_test("Basic per-repo")),
        })),
        calls: Mutex::new(0),
        skip: None,
        split_cost: false,
    };
    let (out, adv, fetch) = run_cred(&mut fx, &host, UnixMillis(10));
    assert!(matches!(out.unwrap(), Outcome::Committed { .. }));
    assert_eq!(*host.calls.lock().unwrap(), 1, "once per attempt");
    assert_eq!(adv, vec![Some("Basic per-repo".to_string())]);
    assert_eq!(fetch, vec![Some("Basic per-repo".to_string())]);

    r.advance("refs/heads/main");
    let before = fx.stored();
    let host = PerRepoCred {
        inner: &plain,
        answer: Err(HostError::CredentialFailure {
            identity: fx.ident.id.clone(),
            detail: "installation token has less than 15 min left".into(),
        }),
        calls: Mutex::new(0),
        skip: None,
        split_cost: false,
    };
    let (out, adv, fetch) = run_cred(&mut fx, &host, UnixMillis(20));
    assert!(matches!(
        out,
        Err(ReconcileError::Host(HostError::CredentialFailure { .. }))
    ));
    assert!(adv.is_empty() && fetch.is_empty(), "no git process ran");
    assert_eq!(fx.stored(), before, "nothing moved");
}

/// D37 (third leak review): a skip for a cause the store does not record
/// otherwise (Azure DevOps maintenance) is persisted with the first time
/// it was seen, moves no tip, and the next successful commit clears it.
#[test]
fn an_unrecorded_skip_is_persisted_until_the_next_commit() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    let plain = plain_host(d.path());
    let live = PerRepoCred {
        inner: &plain,
        answer: Ok(None),
        calls: Mutex::new(0),
        skip: None,
        split_cost: false,
    };
    let (out, _, _) = run_cred(&mut fx, &live, UnixMillis(10));
    assert!(matches!(out.unwrap(), Outcome::Committed { .. }));
    let hold = |fx: &Fx| fx.store.ref_state().unwrap()[&fx.key].sync_hold;
    assert_eq!(hold(&fx), None);

    r.advance("refs/heads/main");
    let before = fx.stored();
    let skipping = PerRepoCred {
        inner: &plain,
        answer: Ok(None),
        calls: Mutex::new(0),
        skip: Some(crate::store::SyncHoldCause::HostMaintenance),
        split_cost: false,
    };
    for at in [20, 30] {
        let (out, adv, _) = run_cred(&mut fx, &skipping, UnixMillis(at));
        assert!(matches!(out.unwrap(), Outcome::Skipped { .. }));
        assert!(adv.is_empty(), "no git work on a skip");
    }
    assert_eq!(fx.stored(), before, "a skip moves no tip");
    assert_eq!(
        hold(&fx),
        Some((
            crate::store::StoredHoldCause::Known(crate::store::SyncHoldCause::HostMaintenance),
            UnixMillis(20)
        )),
        "since is the first skip"
    );

    let (out, _, _) = run_cred(&mut fx, &live, UnixMillis(40));
    assert!(matches!(out.unwrap(), Outcome::Committed { .. }));
    assert_eq!(hold(&fx), None, "a successful commit ends the hold");

    // Maintenance ends with nothing pushed: a no-change reconcile still
    // commits, and clears the hold.
    let (out, _, _) = run_cred(&mut fx, &skipping, UnixMillis(50));
    assert!(matches!(out.unwrap(), Outcome::Skipped { .. }));
    assert!(hold(&fx).is_some());
    let before = fx.stored();
    let (out, _, _) = run_cred(&mut fx, &live, UnixMillis(60));
    assert!(matches!(out.unwrap(), Outcome::Committed { .. }));
    assert_eq!(fx.stored(), before, "nothing moved");
    assert_eq!(hold(&fx), None, "a no-change reconcile ends the hold");
}

/// How the R53 tests' later reconciles see the mirror.
#[derive(Clone, Copy, PartialEq)]
enum CaseMode {
    /// The real fetcher throughout.
    Lossless,
    /// After state 1 the mirror is put in the files format and names are
    /// forced to fold; `git refs migrate` fails (as on git 2.45) and the
    /// re-create works.
    Recreated,
    /// As `Recreated`, and the re-create fails too: held.
    Held,
}

/// R53: on a host with per-ref read (Gerrit `Classes` mode) a reader may
/// see `refs/heads/feat` and not `refs/heads/Feat`. Runs three reconciles:
/// state 1 has `main` and `feat` (always with the real fetcher, so the
/// reader's refs are stored); state 2 adds a hidden `Feat`; state 3
/// deletes it. Returns what happened to the reader's refs (`main`, `feat`:
/// stored tip, or dropped and why) after each, the stored tips after
/// state 2, the two commits, and each reconcile's result (`Ok` or the
/// error's text). The fixture host is plain git: the reconcile does not
/// look at the host kind here, and which refs a reader sees is stated
/// (`main`, `feat`), as a class assignment would. `check` runs after each
/// state with the fixture, the remote and the state's index (0, 1, 2).
#[allow(clippy::type_complexity)]
fn case_variant_states(
    mode: CaseMode,
    check: &dyn Fn(&Fx, &Remote, usize),
) -> (
    Vec<(Vec<(String, Option<String>)>, Vec<(String, DropReason)>)>,
    BTreeMap<String, String>,
    String,
    String,
    Vec<Result<(), String>>,
) {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    // The remote must hold both spellings, also on a case-insensitive
    // filesystem (as `fetch.rs` `case_collisions_survive_with_reftable`).
    let mut mig = lanternfish_core::git::git_cmd(&r.dir);
    mig.args(["refs", "migrate", "--ref-format=reftable"]);
    assert!(mig.status().unwrap().success());
    let main = r.advance("refs/heads/main");
    let feat = r.commit(Some(&main));
    r.set("refs/heads/feat", &feat);
    let visible = ["refs/heads/feat", "refs/heads/main"];
    let view = |fx: &Fx| {
        let stored = fx.stored();
        let tips: Vec<(String, Option<String>)> = visible
            .iter()
            .map(|n| (n.to_string(), stored.get(*n).cloned()))
            .collect();
        let dropped: Vec<(String, DropReason)> = fx
            .store
            .dropped_refs(&fx.key)
            .unwrap()
            .into_iter()
            .filter(|(n, _)| visible.contains(&n.as_str()))
            .collect();
        (tips, dropped)
    };
    let fx = Fx::open(d.path());
    let faulty = {
        let mut f = fx.fetcher.clone();
        f.faults = crate::fetch::Faults {
            fold_names: Some(false),
            fail_migrate: true,
            fail_recreate_init: mode == CaseMode::Held,
            ..Default::default()
        };
        f
    };
    let mut results = Vec::new();
    let mut run = |at: i64, state: usize| {
        let mut fx2 = Fx::open(d.path());
        let out = if state == 0 || mode == CaseMode::Lossless {
            fx2.run_with(None, None, UnixMillis(at))
        } else {
            fx2.run_with(Some(&faulty), None, UnixMillis(at))
        };
        results.push(out.map(|_| ()).map_err(|e| e.to_string()));
    };
    let mut views = Vec::new();
    run(10, 0);
    views.push(view(&fx));
    check(&fx, &r, 0);
    if mode != CaseMode::Lossless {
        // An existing files mirror, as before the upgrade.
        let dir = fx.mirror();
        let mut c = lanternfish_core::git::git_cmd(&dir);
        c.args(["rev-parse", "--show-ref-format"]);
        if String::from_utf8(c.output().unwrap().stdout)
            .unwrap()
            .trim()
            != "files"
        {
            let mut mig = lanternfish_core::git::git_cmd(&dir);
            mig.args(["refs", "migrate", "--ref-format=files"]);
            assert!(mig.status().unwrap().success());
        }
    }
    // State 2: a hidden `Feat` (another class) is pushed.
    let hidden = r.commit(Some(&main));
    r.set("refs/heads/Feat", &hidden);
    run(60_010, 1);
    views.push(view(&fx));
    check(&fx, &r, 1);
    let after_push = fx.stored();
    // State 3: it is deleted again.
    r.delete("refs/heads/Feat");
    run(120_010, 2);
    views.push(view(&fx));
    check(&fx, &r, 2);
    check_invariants(&fx.store, &fx.key);
    (views, after_push, feat, hidden, results)
}

/// `git ls-tree -r <commit>` in `dir`: the commit's whole content (paths
/// and blob ids).
fn tree_of(dir: &Path, commit: &str) -> String {
    let mut c = lanternfish_core::git::git_cmd(dir);
    c.args(["ls-tree", "-r", commit]);
    let out = c.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// R53: when the mirror cannot become lossless (names fold, `git refs
/// migrate` fails as on git 2.45, and the re-create fails), a hidden case
/// variant must still change nothing for the reader. Before R53 every
/// colliding ref was dropped (`CaseCollision`), so pushing a hidden `Feat`
/// took the reader's `feat` out of the index and deleting it put `feat`
/// back: the reader learned a hidden ref's name up to case. Now each
/// reconcile after the upgrade is held with the R53 reason, which names no
/// ref, whatever the refs are, and the reader's `feat` stays stored at its
/// own commit.
#[test]
fn a_hidden_case_variant_never_changes_what_happens_to_a_visible_ref() {
    let (views, _, feat, _, results) = case_variant_states(CaseMode::Held, &|_, _, _| {});
    assert_eq!(results[0], Ok(()), "state 1 is stored normally");
    for (i, r) in results.iter().enumerate().skip(1) {
        let e = r.as_ref().unwrap_err();
        assert!(e.contains(LOSSY_MIRROR_HOLD), "state {}: {e}", i + 1);
        for name in ["feat", "Feat", "main", "refs/"] {
            assert!(
                !e.contains(name),
                "state {}: the hold names {name}: {e}",
                i + 1
            );
        }
    }
    assert_eq!(
        views[0].0[0],
        ("refs/heads/feat".to_string(), Some(feat)),
        "{views:?}"
    );
    assert!(views[0].1.is_empty(), "{views:?}");
    assert_eq!(views[1], views[0], "a hidden case variant was pushed");
    assert_eq!(views[2], views[1], "the hidden case variant was deleted");
}

/// R53: the fallback at reconcile level. An existing files mirror where
/// names fold, `git refs migrate` failing: the re-create makes it reftable
/// on the first reconcile after the upgrade, which then stores the hidden
/// `Feat` beside the reader's `feat`, each at its own commit, and drops
/// nothing for a collision.
#[test]
fn a_recreated_mirror_keeps_every_case_variant() {
    let (views, after_push, feat, hidden, results) =
        case_variant_states(CaseMode::Recreated, &|_, _, _| {});
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    assert_eq!(views[1], views[0]);
    assert_eq!(views[2], views[0]);
    assert_eq!(after_push.get("refs/heads/feat"), Some(&feat));
    assert_eq!(after_push.get("refs/heads/Feat"), Some(&hidden));
}

/// R53, the working path and the dangerous direction: with the drop rule
/// gone, a hidden spelling's commit must never be served under the visible
/// name. The hidden `Feat` has its own commit and content. In every state
/// the visible `feat`'s stored tip is `feat`'s own commit, the mirror's
/// `refs/heads/feat` resolves to it, and that commit's tree in the mirror
/// is the remote `feat`'s tree, never `Feat`'s; the hidden `Feat` is
/// stored at its own commit, never dropped. Where names fold the mirror
/// must be reftable (never files): on macOS (APFS, case-insensitive by
/// default) this runs the reftable path, on a Linux CI host (ext4,
/// case-sensitive) the files path; both directions are covered across
/// the two. A Linux `casefold` directory would run the reftable path
/// there too; the test does not create one (it needs `chattr +F` on an
/// ext4 volume formatted with the casefold feature).
#[test]
fn a_lossless_mirror_keeps_every_case_variant() {
    let check = |fx: &Fx, r: &Remote, state: usize| {
        let dir = fx.mirror();
        let format = {
            let mut c = lanternfish_core::git::git_cmd(&dir);
            c.args(["rev-parse", "--show-ref-format"]);
            String::from_utf8(c.output().unwrap().stdout)
                .unwrap()
                .trim()
                .to_string()
        };
        if !crate::fetch::names_are_distinct(&dir).unwrap() {
            assert_eq!(format, "reftable", "state {state}: names fold here");
        }
        let feat = r.tip("refs/heads/feat").unwrap();
        let local = fx
            .fetcher
            .local_tips(&MirrorHandle { dir: dir.clone() })
            .unwrap();
        assert_eq!(
            local
                .get("refs/heads/feat")
                .map(|l| l.tip.oid.as_str().to_string()),
            Some(feat.clone()),
            "state {state} ({format}): the mirror's feat is feat's own commit"
        );
        assert_eq!(
            fx.stored().get("refs/heads/feat"),
            Some(&feat),
            "state {state}: the stored feat is feat's own commit"
        );
        assert_eq!(
            tree_of(&dir, &feat),
            tree_of(&r.dir, &feat),
            "state {state}: feat's content in the mirror"
        );
        assert!(
            fx.store
                .dropped_refs(&fx.key)
                .unwrap()
                .iter()
                .all(|(_, why)| *why != DropReason::CaseCollision),
            "state {state}: no ref is dropped for a collision"
        );
        if let Some(hidden) = r.tip("refs/heads/Feat") {
            assert_ne!(tree_of(&r.dir, &hidden), tree_of(&r.dir, &feat));
            assert_eq!(
                local
                    .get("refs/heads/Feat")
                    .map(|l| l.tip.oid.as_str().to_string()),
                Some(hidden.clone()),
                "state {state}: the hidden Feat is kept at its own commit"
            );
        }
    };
    let (views, after_push, feat, hidden, results) =
        case_variant_states(CaseMode::Lossless, &check);
    assert!(results.iter().all(Result::is_ok), "{results:?}");
    assert_ne!(feat, hidden);
    assert_eq!(
        views[0].0[0],
        ("refs/heads/feat".to_string(), Some(feat.clone())),
        "{views:?}"
    );
    assert!(views[0].1.is_empty(), "{views:?}");
    assert_eq!(views[1], views[0]);
    assert_eq!(views[2], views[0]);
    assert_eq!(after_push.get("refs/heads/Feat"), Some(&hidden));
    assert_eq!(after_push.get("refs/heads/feat"), Some(&feat));
}

// ---- R48 / R49: hidden activity must not freeze visible refs ------------
//
// On a Gerrit repo in `Classes` mode the mirror holds every class's refs,
// so the reconcile below runs over refs some readers cannot see. The
// reconcile is host-agnostic: a plain-git remote with a name partition
// (`R4X_VISIBLE` vs the rest) stands in for a reader's classes. The serve
// role discloses no repo-level state to a `Classes` reader (L4), so what
// the store does to the visible refs is the reader's whole view of a sync
// round. Requirement under test: it is the same whatever the hidden refs
// do. See docs/status/hidden-activity-freeze.md.

/// The refs the restricted reader can see.
const R4X_VISIBLE: [&str; 2] = ["refs/heads/main", "refs/heads/vis"];

/// For each visible ref on the host: does the store hold it at the host's
/// tip? This is what a reader who can also read the host compares.
fn visible_view(fx: &Fx, r: &Remote) -> BTreeMap<String, bool> {
    let stored = fx.stored();
    r.refs()
        .into_iter()
        .filter(|(n, _)| R4X_VISIBLE.contains(&n.as_str()))
        .map(|(n, oid)| {
            let current = stored.get(&n) == Some(&oid);
            (n, current)
        })
        .collect()
}

/// A root commit holding `bytes` of incompressible content (a hidden
/// pusher's large push). Returns its oid.
fn big_commit(r: &Remote, bytes: usize, seed: u64) -> String {
    use rand::{RngCore, SeedableRng};
    use std::io::Write as _;
    use std::process::Stdio;
    let mut data = vec![0u8; bytes];
    rand_chacha::ChaCha8Rng::seed_from_u64(seed).fill_bytes(&mut data);
    let git = |args: &[&str], stdin: Option<&[u8]>| -> String {
        let mut c = lanternfish_core::git::git_cmd(&r.dir);
        ident(&mut c)
            .args(args)
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = c.spawn().unwrap();
        if let Some(b) = stdin {
            child.stdin.take().unwrap().write_all(b).unwrap();
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    let blob = git(&["hash-object", "-w", "--stdin"], Some(&data));
    let tree = git(
        &["mktree"],
        Some(format!("100644 blob {blob}\tbig.bin\n").as_bytes()),
    );
    git(&["commit-tree", &tree, "-m", "big"], None)
}

/// R48 (backlog): `budget.max_mirror_bytes` is checked against the whole
/// mirror's object bytes, hidden refs' objects included, and the quarantine
/// it triggers freezes the whole repo. A hidden pusher can therefore stop
/// the visible refs from updating, and deleting the hidden ref does not
/// bring them back (quarantine is terminal; mirror objects are never
/// pruned).
///
/// State 1: visible refs only, a cap with room for their growth. State 2:
/// a hidden ref with 4 MiB of incompressible content is pushed while a
/// visible ref moves. State 3: the hidden ref is deleted and the visible
/// ref moves again. The visible projection must be identical to the
/// control run (no hidden activity) in every state.
///
/// Unbuilt: written without a build (heavy-job rule); expected to fail in
/// state 2 until the fix lands.
#[test]
#[ignore = "R48 leak: max_mirror_bytes counts hidden refs' objects and quarantines the whole repo"]
fn hidden_bytes_never_freeze_visible_refs() {
    let run = |hidden: bool| -> Vec<BTreeMap<String, bool>> {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&remote_dir(d.path()));
        r.advance("refs/heads/main");
        r.advance("refs/heads/vis");
        let mut fx = Fx::open(d.path());
        fx.changes(UnixMillis(10));
        let mut views = vec![visible_view(&fx, &r)];
        // Room for the visible refs' growth, not for 4 MiB more.
        let used = lanternfish_corpus::mirror::dir_size(&fx.mirror().join("objects"));
        fx.fetcher.cfg.max_mirror_bytes = used + (1 << 20);

        // State 2: the hidden push, while a visible ref moves.
        if hidden {
            let c = big_commit(&r, 4 << 20, 48);
            r.set("refs/heads/hidden", &c);
        }
        r.advance("refs/heads/vis");
        let _ = fx.run_with(None, None, UnixMillis(20));
        views.push(visible_view(&fx, &r));

        // State 3: the hidden ref is gone again.
        if hidden {
            r.delete("refs/heads/hidden");
        }
        r.advance("refs/heads/vis");
        for at in [30, 40] {
            let _ = fx.run_with(None, None, UnixMillis(at));
        }
        views.push(visible_view(&fx, &r));
        views
    };
    let control = run(false);
    assert!(
        control
            .iter()
            .all(|v| v.len() == 2 && v.values().all(|current| *current)),
        "control: the cap leaves room for the visible refs: {control:?}"
    );
    let pushed = run(true);
    for (i, (want, got)) in control.iter().zip(&pushed).enumerate() {
        assert_eq!(
            got,
            want,
            "state {}: hidden activity changed what happens to the visible refs",
            i + 1
        );
    }
}

/// R49: the advertisement caps (`AdvertCaps::max_refs`, 500 000 heads and
/// tags with peeled lines counted; `max_bytes`, 64 MiB) count every
/// advertised ref, hidden ones included. A cap hit used to fail the whole
/// reconcile, so a hidden pusher could stop the visible refs from
/// updating. Now a cap hit keeps the stored refs updating and drops every
/// new ref (all or nothing).
///
/// Both caps, scaled down: state 1 visible refs only; state 2 three hidden
/// branches (on an existing commit: no object bytes, names only) while a
/// visible ref moves; state 3 the hidden branches deleted and the visible
/// ref moved again. The visible projection must be identical to the
/// control run in every state.
#[test]
fn hidden_refs_never_fail_the_advertisement_for_visible_refs() {
    let scaled = [
        // 2 visible refs fit; 2 + 3 hidden do not.
        AdvertCaps {
            max_refs: 4,
            ..AdvertCaps::default()
        },
        // The visible advertisement is under 200 bytes (symref line, HEAD,
        // two refs); each hidden line is 162.
        AdvertCaps {
            max_bytes: 400,
            ..AdvertCaps::default()
        },
    ];
    for caps in scaled {
        let run = |hidden: bool| -> Vec<BTreeMap<String, bool>> {
            let d = tempfile::tempdir().unwrap();
            let r = Remote::init(&remote_dir(d.path()));
            r.advance("refs/heads/main");
            r.advance("refs/heads/vis");
            let mut fx = Fx::open(d.path());
            fx.adv.caps = caps;
            let _ = fx.run_with(None, None, UnixMillis(10));
            let mut views = vec![visible_view(&fx, &r)];

            let hidden_refs: Vec<String> = (0..3)
                .map(|i| format!("refs/heads/hidden/{i}-{}", "x".repeat(100)))
                .collect();
            if hidden {
                let c = r.tip("refs/heads/main").unwrap();
                for n in &hidden_refs {
                    r.set(n, &c);
                }
            }
            r.advance("refs/heads/vis");
            let _ = fx.run_with(None, None, UnixMillis(20));
            views.push(visible_view(&fx, &r));

            if hidden {
                for n in &hidden_refs {
                    r.delete(n);
                }
            }
            r.advance("refs/heads/vis");
            let _ = fx.run_with(None, None, UnixMillis(30));
            views.push(visible_view(&fx, &r));
            views
        };
        let control = run(false);
        assert!(
            control
                .iter()
                .all(|v| v.len() == 2 && v.values().all(|current| *current)),
            "{caps:?} control: the cap fits the visible refs: {control:?}"
        );
        let pushed = run(true);
        for (i, (want, got)) in control.iter().zip(&pushed).enumerate() {
            assert_eq!(
                got,
                want,
                "{caps:?} state {}: hidden refs changed what happens to the visible refs",
                i + 1
            );
        }
    }
}

/// R49 review M2: over an advertisement cap, the advertised HEAD's target
/// is kept like a stored ref (one ref the host chooses, so what survives
/// does not depend on hidden refs). A default-branch rename while over
/// the cap (new `next`, HEAD to it, old `main` deleted) leaves the repo
/// with the new default among its stored refs, so the indexer does not
/// hold it (`default_hold` is `None`); the stored refs keep updating and
/// every other new ref is still dropped.
#[test]
fn over_an_advertisement_cap_a_default_branch_rename_is_followed() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    r.advance("refs/heads/vis");
    let mut fx = Fx::open(d.path());
    fx.adv.caps = AdvertCaps {
        max_refs: 3,
        ..AdvertCaps::default()
    };
    fx.run_with(None, None, UnixMillis(10)).unwrap();
    let default = |fx: &Fx| fx.store.repo(&fx.key).unwrap().unwrap().default_branch;
    assert_eq!(default(&fx).as_deref(), Some("refs/heads/main"));

    r.advance("refs/heads/next");
    r.advance("refs/heads/other");
    r.advance("refs/heads/zz-hidden");
    let mut c = lanternfish_core::git::git_cmd(&remote_dir(d.path()));
    c.args(["symbolic-ref", "HEAD", "refs/heads/next"]);
    assert!(c.status().unwrap().success());
    r.delete("refs/heads/main");
    r.advance("refs/heads/vis");
    let mut out = fx.run_with(None, None, UnixMillis(20)).unwrap();
    // The delete guard may want a second look at `main`'s absence.
    for t in [30, 40, 50] {
        if !fx.stored().contains_key("refs/heads/main") {
            break;
        }
        out = fx.run_with(None, None, UnixMillis(t)).unwrap();
    }
    assert!(
        matches!(out, Outcome::Committed { over_cap: true, .. }),
        "{out:?}"
    );
    let stored = fx.stored();
    assert_eq!(default(&fx).as_deref(), Some("refs/heads/next"));
    assert_eq!(
        stored.get("refs/heads/next"),
        r.refs().get("refs/heads/next")
    );
    assert_eq!(stored.get("refs/heads/vis"), r.refs().get("refs/heads/vis"));
    assert!(!stored.contains_key("refs/heads/main"), "{stored:?}");
    assert!(!stored.contains_key("refs/heads/other"));
    assert!(!stored.contains_key("refs/heads/zz-hidden"));
    // The indexer's predicate: the default is among the stored refs.
    let d = default(&fx).unwrap();
    assert!(
        stored.contains_key(&d),
        "the repo would be held for its default"
    );
}

/// R49: over an advertisement cap the reconcile commits. Stored refs
/// update and a stored ref gone from the host is deleted; every new ref,
/// wherever it sorts, is dropped without a `ref_dropped` row; the
/// `ref_cap` hold commits with the tips (`since` kept while it lasts) and
/// clears at the first run under the caps, which admits the new refs.
#[test]
fn over_an_advertisement_cap_new_refs_wait_and_the_hold_commits_with_the_tips() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    r.advance("refs/heads/m-old");
    let mut fx = Fx::open(d.path());
    fx.adv.caps = AdvertCaps {
        max_refs: 3,
        ..AdvertCaps::default()
    };
    let hold = |fx: &Fx| fx.store.ref_state().unwrap()[&fx.key].sync_hold;
    assert!(matches!(
        fx.run_with(None, None, UnixMillis(10)).unwrap(),
        Outcome::Committed { .. }
    ));
    assert_eq!(hold(&fx), None);

    // Over: two new refs, one sorting before every stored ref.
    r.advance("refs/heads/a-new");
    r.advance("refs/heads/z-new");
    r.advance("refs/heads/main");
    for at in [20, 30] {
        let out = fx.run_with(None, None, UnixMillis(at)).unwrap();
        assert!(matches!(out, Outcome::Committed { .. }), "{out:?}");
        assert_eq!(
            hold(&fx),
            Some((
                crate::store::StoredHoldCause::Known(crate::store::SyncHoldCause::RefCap),
                UnixMillis(20)
            )),
            "since is the first run over the cap"
        );
    }
    let host = r.refs();
    let stored = fx.stored();
    assert_eq!(stored.get("refs/heads/main"), host.get("refs/heads/main"));
    assert!(!stored.contains_key("refs/heads/a-new"));
    assert!(!stored.contains_key("refs/heads/z-new"));
    let dropped = fx.store.dropped_ref_info(&fx.key).unwrap();
    assert!(dropped.is_empty(), "no drop row for a new ref: {dropped:?}");

    // Still over (main, a-new, z-new, plus one more), and a stored ref
    // deleted on the host: a complete advertisement, so a real delete.
    r.delete("refs/heads/m-old");
    r.advance("refs/heads/q-new");
    fx.run_with(None, None, UnixMillis(40)).unwrap();
    assert!(!fx.stored().contains_key("refs/heads/m-old"));
    assert!(hold(&fx).is_some());

    // Under the caps again: the hold clears and the new refs are admitted.
    r.delete("refs/heads/q-new");
    fx.run_with(None, None, UnixMillis(50)).unwrap();
    assert_eq!(hold(&fx), None);
    let stored = fx.stored();
    assert!(stored.contains_key("refs/heads/a-new") && stored.contains_key("refs/heads/z-new"));
}

/// A fetcher whose fetch git refuses (TM-G8, an object check), and which
/// otherwise delegates.
struct ObjectRefused<'a> {
    inner: &'a dyn RefFetcher,
}

impl RefFetcher for ObjectRefused<'_> {
    fn ensure_mirror(&self, key: &RepoKey) -> Result<MirrorHandle, HostError> {
        self.inner.ensure_mirror(key)
    }
    fn lock(&self, m: &MirrorHandle) -> Result<MirrorLock, HostError> {
        self.inner.lock(m)
    }
    fn local_tips(&self, m: &MirrorHandle) -> Result<BTreeMap<String, LocalTip>, HostError> {
        self.inner.local_tips(m)
    }
    fn fetch_refs(
        &self,
        _m: &MirrorHandle,
        _url: &str,
        _refs: &[String],
        _cred: &GitCred,
        _max_bytes: u64,
    ) -> Result<FetchOutcome, HostError> {
        Err(HostError::ObjectCheck {
            msg_id: "hasDotgit".into(),
            object: "0".repeat(40),
        })
    }
    fn delete_local_refs(&self, m: &MirrorHandle, refs: &[String]) -> Result<(), HostError> {
        self.inner.delete_local_refs(m, refs)
    }
    fn tip_times(
        &self,
        m: &MirrorHandle,
        refs: &[String],
    ) -> Result<BTreeMap<String, UnixMillis>, HostError> {
        self.inner.tip_times(m, refs)
    }
    fn ensure_lossless_refs(&self, m: &MirrorHandle) -> Result<bool, HostError> {
        self.inner.ensure_lossless_refs(m)
    }
}

/// R61 B2 residual: the paths that record what was advertised and return
/// before 5a (an object-check refusal, an over-cap quarantine) are
/// bracketed too. A URL that stops serving this repo between the first
/// check and the advertisement (the other repository's names and size)
/// records nothing: no sync error naming its refs, no dropped names, no
/// quarantine. Confirmed, each path records as before. The URL stays
/// turned, so the retried attempt (`attempts: 2`) stops at step 1b: three
/// checks.
#[test]
fn location_check_brackets_object_check_and_over_cap_records() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    let inner = fx.fetcher.clone();
    let refused = ObjectRefused { inner: &inner };

    // Object check, the URL turned: nothing recorded.
    let (loc, calls) = scripted(vec![Ok(()), Err(moved()), Err(moved())]);
    fx.loc = Some(loc);
    let e = fx
        .run_with(Some(&refused), None, UnixMillis(10))
        .unwrap_err();
    assert!(
        matches!(e, ReconcileError::Host(HostError::Transient { .. })),
        "{e:?}"
    );
    assert_eq!(calls.lock().unwrap().len(), 3);
    assert!(fx.store.sync_error(&fx.key).unwrap().is_none());
    // Confirmed: recorded as before (TM-G8).
    let (loc, _) = scripted(vec![]);
    fx.loc = Some(loc);
    let e = fx
        .run_with(Some(&refused), None, UnixMillis(20))
        .unwrap_err();
    assert!(
        matches!(e, ReconcileError::Host(HostError::ObjectCheck { .. })),
        "{e:?}"
    );
    assert!(fx.store.sync_error(&fx.key).unwrap().is_some());

    for refs in crate::fetch::kill_tests::Refs::BOTH {
        over_cap_records_are_bracketed(refs);
    }
}

/// The over-cap half. The fetch is killed over the cap when its refs are in
/// place and git holds no lock: there are refs to drop, and nothing depends
/// on the moment of the kill. (With its locks held: the tests below.)
fn over_cap_records_are_bracketed(refs: crate::fetch::kill_tests::Refs) {
    use crate::fetch::kill_tests::{CAP, Refs, Stop};
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    fx.fetcher.faults = refs.faults();
    let mirror = crate::fetch::mirror_dir(&fx.fetcher.cfg.root, &fx.key);
    let stop = Stop::new(d.path(), &mirror);
    fx.fetcher.cfg.git.extra_config.push(stop.config());
    fx.fetcher.cfg.max_mirror_bytes = CAP;
    // Made before the hook is armed: `git init` runs ref transactions too.
    fx.fetcher.ensure_mirror(&fx.key).unwrap();
    assert_eq!(Refs::of(&mirror), refs);

    // The URL turned: no quarantine, no dropped names.
    let (loc, calls) = scripted(vec![Ok(()), Err(moved()), Err(moved())]);
    fx.loc = Some(loc);
    stop.arm_after_the_refs(Stop::OVER_CAP);
    let e = fx.run_with(None, None, UnixMillis(10)).unwrap_err();
    assert!(
        matches!(&e, ReconcileError::Host(HostError::Transient { detail })
            if detail == "the git URL no longer names this repository"),
        "{e:?}"
    );
    assert!(stop.reached());
    assert_eq!(stop.refs(), ["refs/heads/main"], "there was a ref to drop");
    assert_eq!(calls.lock().unwrap().len(), 3);
    assert!(fx.store.dropped_refs(&fx.key).unwrap().is_empty());
    assert_ne!(
        fx.store.repo(&fx.key).unwrap().unwrap().state,
        RepoState::Quarantined
    );
    let m = MirrorHandle { dir: fx.mirror() };
    assert!(
        fx.fetcher.local_tips(&m).unwrap().is_empty(),
        "fetched refs dropped"
    );
    assert_eq!(stop.left(), [""; 0]);

    // Confirmed: quarantined as before, at the very next run.
    let (loc, calls) = scripted(vec![]);
    fx.loc = Some(loc);
    stop.arm_after_the_refs(Stop::OVER_CAP);
    let out = fx.run(UnixMillis(20));
    assert!(matches!(out, Outcome::Quarantined { .. }), "{out:?}");
    assert!(stop.reached());
    assert_eq!(calls.lock().unwrap().len(), 2, "before and after");
    assert_eq!(
        fx.store.dropped_refs(&fx.key).unwrap(),
        [("refs/heads/main".into(), DropReason::RepoCap)]
    );
    assert_eq!(
        fx.store.repo(&fx.key).unwrap().unwrap().state,
        RepoState::Quarantined
    );
}

/// The over-cap half of the test above, with the kill at each moment when
/// git's lock does not say whose it is. The lock stays, the next run refuses
/// the mirror, and the repository is quarantined once the lock is stale.
#[test]
fn a_kill_while_a_lock_has_no_pid_beside_it_delays_the_quarantine() {
    delayed_quarantine(crate::fetch::kill_tests::Refs::Files);
}

/// The same in a reftable mirror, where the lock is the whole stack's.
#[test]
fn a_kill_while_a_reftable_lock_has_no_pid_beside_it_delays_the_quarantine() {
    delayed_quarantine(crate::fetch::kill_tests::Refs::Table);
}

fn delayed_quarantine(refs: crate::fetch::kill_tests::Refs) {
    use crate::fetch::kill_tests::{CAP, MOMENTS_WITHOUT_PID, Stop, locked_without_pid};
    let locked = refs.locked("refs/heads/main");
    let lock = format!("{locked}.lock");
    for (moment, script) in MOMENTS_WITHOUT_PID {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&remote_dir(d.path()));
        r.advance("refs/heads/main");
        let mut fx = Fx::open(d.path());
        fx.fetcher.faults = refs.faults();
        let mirror = crate::fetch::mirror_dir(&fx.fetcher.cfg.root, &fx.key);
        let stop = Stop::new(d.path(), &mirror);
        fx.fetcher.cfg.git.extra_config.push(stop.config());
        fx.fetcher.cfg.max_mirror_bytes = CAP;
        // Made before the hook is armed: `git init` runs ref transactions too.
        fx.fetcher.ensure_mirror(&fx.key).unwrap();

        let (loc, _) = scripted(vec![Ok(()), Err(moved()), Err(moved())]);
        fx.loc = Some(loc);
        stop.arm(&format!("{script}\n{}", Stop::OVER_CAP));
        assert!(fx.run_with(None, None, UnixMillis(10)).is_err());
        assert!(stop.reached(), "{moment}");
        assert_eq!(stop.left(), [lock.as_str()], "{moment}");
        assert!(locked_without_pid(&mirror, "refs/heads/main"), "{moment}");

        let (loc, _) = scripted(vec![]);
        fx.loc = Some(loc);
        stop.arm(Stop::OVER_CAP);
        let got = fx.run_with(None, None, UnixMillis(20));
        assert!(
            matches!(&got, Err(ReconcileError::Host(HostError::Transient { detail }))
                if detail == "mirror has a fresh lock file"),
            "{moment}: {got:?}"
        );
        assert!(!stop.reached(), "{moment}");
        fx.fetcher.cfg.stale_lock_age = Duration::ZERO;
        let out = fx.run(UnixMillis(20));
        assert!(matches!(out, Outcome::Quarantined { .. }), "{out:?}");
        assert!(stop.reached(), "{moment}");
        check_invariants(&fx.store, &fx.key);

        // A lock that names a process is never taken for one of these.
        std::fs::write(mirror.join(&lock), "").unwrap();
        std::fs::write(mirror.join(format!("{locked}~pid.lock")), "pid 1\n").unwrap();
        assert!(!locked_without_pid(&mirror, "refs/heads/main"));
    }
}

/// The over-cap half of the test above, with git stopped while it holds its
/// ref locks: the kill leaves no lock, so the names are dropped although the
/// location check failed right after it, and the next run quarantines at
/// once instead of waiting for the lock to age.
#[test]
fn a_kill_with_ref_locks_held_does_not_delay_the_quarantine() {
    prompt_quarantine(crate::fetch::kill_tests::Refs::Files);
}

/// The same in a reftable mirror.
#[test]
fn a_kill_with_the_reftable_lock_held_does_not_delay_the_quarantine() {
    prompt_quarantine(crate::fetch::kill_tests::Refs::Table);
}

fn prompt_quarantine(refs: crate::fetch::kill_tests::Refs) {
    use crate::fetch::kill_tests::{CAP, Stop};
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    fx.fetcher.faults = refs.faults();
    let mirror = crate::fetch::mirror_dir(&fx.fetcher.cfg.root, &fx.key);
    let stop = Stop::new(d.path(), &mirror);
    fx.fetcher.cfg.git.extra_config.push(stop.config());
    fx.fetcher.cfg.max_mirror_bytes = CAP;
    // Made before the hook is armed: `git init` runs ref transactions too.
    fx.fetcher.ensure_mirror(&fx.key).unwrap();
    // What is left is compared by name, and that no lock is left holds in
    // either format: without this the test passes on the wrong one.
    assert_eq!(crate::fetch::kill_tests::Refs::of(&mirror), refs);

    let (loc, calls) = scripted(vec![Ok(()), Err(moved()), Err(moved())]);
    fx.loc = Some(loc);
    stop.arm(Stop::OVER_CAP);
    assert!(fx.run_with(None, None, UnixMillis(10)).is_err());
    assert!(stop.reached());
    assert_eq!(calls.lock().unwrap().len(), 3);
    let lock = format!("{}.lock", refs.locked("refs/heads/main"));
    assert_eq!(stop.left(), stop.kept(&[&lock]));
    // A git before 2.54: the next run finds a lock that may be another's.
    if !stop.named() {
        return;
    }

    let (loc, _) = scripted(vec![]);
    fx.loc = Some(loc);
    stop.arm(Stop::OVER_CAP);
    let out = fx.run_with(None, None, UnixMillis(20));
    assert!(matches!(out, Ok(Outcome::Quarantined { .. })), "{out:?}");
    assert!(stop.reached());
    check_invariants(&fx.store, &fx.key);
}

/// R61 B2 residual: an attempt that fetches nothing but would still write
/// what the advertisement says (here a deleted branch) is bracketed after
/// the advertisement too; a quiet poll is not (one read).
#[test]
fn location_check_brackets_writes_without_a_fetch() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    r.advance("refs/heads/feature");
    let mut fx = Fx::open(d.path());
    assert_eq!(fx.changes(UnixMillis(10)).len(), 2);
    let before = fx.stored();

    // Quiet: one check, before the advertisement.
    let (loc, calls) = scripted(vec![]);
    fx.loc = Some(loc);
    assert!(fx.changes(UnixMillis(20)).is_empty());
    assert_eq!(calls.lock().unwrap().len(), 1, "a quiet poll reads once");

    // A deleted branch, and the URL turned after the first check:
    // nothing is written.
    r.delete("refs/heads/feature");
    let (loc, calls) = scripted(vec![Ok(()), Err(moved()), Err(moved())]);
    fx.loc = Some(loc);
    assert!(fx.run_with(None, None, UnixMillis(30)).is_err());
    assert_eq!(calls.lock().unwrap().len(), 3);
    assert_eq!(fx.stored(), before, "nothing committed");
    assert!(fx.store.dropped_refs(&fx.key).unwrap().is_empty());

    // Confirmed after the advertisement: the write goes ahead.
    let (loc, calls) = scripted(vec![]);
    fx.loc = Some(loc);
    assert!(matches!(
        fx.run(UnixMillis(100_000)),
        Outcome::Committed { .. }
    ));
    assert_eq!(calls.lock().unwrap().len(), 2, "before and after");
    check_invariants(&fx.store, &fx.key);
}

// ---- R83 step 2: red tests (docs/design/location-check-cost.md §6) ----------

/// Logs each advertisement into the shared [`Events`] log.
struct LoggingAdv<'a> {
    inner: &'a GitAdvertiser,
    events: Events,
}

impl Advertiser for LoggingAdv<'_> {
    fn advertise(
        &self,
        remote: &GitRemote,
        cred: &GitCred,
        known: &std::sync::Arc<BTreeSet<String>>,
    ) -> Result<Advertisement, HostError> {
        self.events.lock().unwrap().push("advertise");
        self.inner.advertise(remote, cred, known)
    }
}

/// The URL serves X (`x.git`) for the fetch only: the remote directory is
/// swapped for X around each fetch and swapped back after it, so the
/// advertisement and every location check see the original.
struct TurnAtFetch<'a> {
    inner: &'a dyn RefFetcher,
    root: PathBuf,
}

impl RefFetcher for TurnAtFetch<'_> {
    fn ensure_mirror(&self, key: &RepoKey) -> Result<MirrorHandle, HostError> {
        self.inner.ensure_mirror(key)
    }
    fn lock(&self, m: &MirrorHandle) -> Result<MirrorLock, HostError> {
        self.inner.lock(m)
    }
    fn local_tips(&self, m: &MirrorHandle) -> Result<BTreeMap<String, LocalTip>, HostError> {
        self.inner.local_tips(m)
    }
    fn fetch_refs(
        &self,
        m: &MirrorHandle,
        url: &str,
        refs: &[String],
        cred: &GitCred,
        max_bytes: u64,
    ) -> Result<FetchOutcome, HostError> {
        let orig = remote_dir(&self.root);
        let aside = self.root.join("orig.git");
        let x = self.root.join("x.git");
        std::fs::rename(&orig, &aside).unwrap();
        std::fs::rename(&x, &orig).unwrap();
        let r = self.inner.fetch_refs(m, url, refs, cred, max_bytes);
        std::fs::rename(&orig, &x).unwrap();
        std::fs::rename(&aside, &orig).unwrap();
        r
    }
    fn delete_local_refs(&self, m: &MirrorHandle, refs: &[String]) -> Result<(), HostError> {
        self.inner.delete_local_refs(m, refs)
    }
    fn tip_times(
        &self,
        m: &MirrorHandle,
        refs: &[String],
    ) -> Result<BTreeMap<String, UnixMillis>, HostError> {
        self.inner.tip_times(m, refs)
    }
    fn ensure_lossless_refs(&self, m: &MirrorHandle) -> Result<bool, HostError> {
        self.inner.ensure_lossless_refs(m)
    }
}

impl Fx {
    /// A reconcile with an optional advertiser, and the [`CommitFacts`]
    /// the plan saw.
    fn run_facts(
        &mut self,
        adv: Option<&dyn Advertiser>,
        now: UnixMillis,
    ) -> (Result<Outcome, ReconcileError>, Option<CommitFacts>) {
        self.run_full(None, adv, None, now)
    }

    /// A reconcile with optional host, advertiser and fetcher overrides,
    /// and the [`CommitFacts`] the plan saw.
    fn run_full(
        &mut self,
        host: Option<&dyn CodeHost>,
        adv: Option<&dyn Advertiser>,
        fetcher: Option<&dyn RefFetcher>,
        now: UnixMillis,
    ) -> (Result<Outcome, ReconcileError>, Option<CommitFacts>) {
        let mut seen = None;
        let r = Reconciler {
            host: host.unwrap_or(&self.host),
            identity: &self.ident,
            policy: &self.policy,
            advertiser: adv.unwrap_or(&self.adv),
            fetcher: fetcher.unwrap_or(&self.fetcher),
            cred: GitCred::none(),
            cfg: self.cfg,
            hook: None,
            pr_sources: self.prs.as_deref(),
            location: self.loc.as_deref(),
        };
        let out = r.reconcile(
            &mut self.store,
            &mut self.budget,
            &self.key,
            ChangeCause::Poll,
            Tier::WarmCold,
            now,
            &mut |f| {
                seen = Some(*f);
                None
            },
        );
        (out, seen)
    }
}

type Located = (
    Box<dyn GitLocation>,
    std::sync::Arc<Mutex<Vec<String>>>,
    std::sync::Arc<Mutex<usize>>,
);

/// A [`Scripted`] location that answers `confirmed_since` with `since`,
/// passes every check, and logs checks into `events`.
fn confirmed(since: Option<UnixMillis>, events: Option<Events>) -> Located {
    located(vec![], since, events)
}

/// A [`Scripted`] location with check answers in order (then `Ok`).
fn located(
    answers: Vec<Result<(), HostError>>,
    since: Option<UnixMillis>,
    events: Option<Events>,
) -> Located {
    let s = Scripted {
        answers: Mutex::new(answers),
        since: Mutex::new(since),
        events,
        ..Default::default()
    };
    let (calls, evicts) = (s.calls.clone(), s.evicts.clone());
    (Box::new(s), calls, evicts)
}

/// R83 test 9a (R-1, the oid pin): the URL turns to X between the
/// advertisement and the fetch, and back before the check after it. The
/// advertisement, the checks (and R) see the original, so only the pin
/// (fetched tip == advertised oid) stands between X's objects and the
/// store. Nothing of X's is committed, the fetched refs leave the mirror,
/// the attempt fails `Transient` and the repo's confirmation is evicted.
#[test]
fn a_turn_between_a_and_f_commits_no_foreign_content() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    let o1 = r.advance("refs/heads/main");
    let x = Remote::init(&d.path().join("x.git"));
    let x1 = x.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    // One attempt, so the turn is not retried away (the retry would fetch
    // the original and commit it).
    fx.cfg.attempts = 1;
    let (loc, _, _) = confirmed(None, None);
    fx.loc = Some(loc);
    assert_eq!(fx.changes(UnixMillis(10)).len(), 1);
    assert_eq!(fx.stored()["refs/heads/main"], o1);

    // The original moves on, so the next poll fetches `main`.
    let o2 = r.advance("refs/heads/main");
    assert_ne!(o2, x1);
    let (loc, calls, evicts) = confirmed(None, None);
    fx.loc = Some(loc);
    let inner = fx.fetcher.clone();
    let turn = TurnAtFetch {
        inner: &inner,
        root: d.path().to_path_buf(),
    };
    let res = fx.run_with(Some(&turn), None, UnixMillis(20));

    assert!(
        !fx.stored().values().any(|o| *o == x1),
        "a stored tip moved to X's oid {x1}: {res:?}"
    );
    assert_eq!(fx.stored()["refs/heads/main"], o1, "the stored tip is kept");
    assert!(
        matches!(res, Err(ReconcileError::Host(HostError::Transient { .. }))),
        "{res:?}"
    );
    let m = MirrorHandle { dir: fx.mirror() };
    assert!(
        !fx.fetcher
            .local_tips(&m)
            .unwrap()
            .values()
            .any(|l| l.tip.oid.as_str() == x1),
        "X's tip left the mirror's refs"
    );
    assert!(
        !calls.lock().unwrap().is_empty(),
        "the checks ran and passed"
    );
    assert_eq!(*evicts.lock().unwrap(), 1, "the confirmation is evicted");
    check_invariants(&fx.store, &fx.key);
}

/// R83 test 12b (R-2): the original was last polled at `t_prev`, pushed
/// at `t_p`, then replaced by a copy holding the old tips. A listing at
/// `t_L` still confirms (the copy answers to the old id), and
/// `confirmed_since` answers the last poll at or before the listing,
/// `t_prev`. The quiet poll records `confirmed_at = t_prev`, never `t_L`
/// and never the poll's own start: nothing confirmed its advertisement.
/// (The mutation "`confirmed_at` = listing start" lives in the daemon's
/// map; its red is shown there, test 15.)
#[test]
fn a_stale_copy_never_dates_the_repo_at_the_listing() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    let t_prev = UnixMillis(1_000_000);
    let (loc, _, _) = confirmed(None, None);
    fx.loc = Some(loc);
    assert_eq!(fx.changes(t_prev).len(), 1);
    let before = fx.stored();

    // A copy of the original as it was at t_prev; the original is pushed
    // at t_p; the copy takes the original's place.
    let copy = d.path().join("copy.git");
    let st = std::process::Command::new("cp")
        .arg("-R")
        .arg(remote_dir(d.path()))
        .arg(&copy)
        .status()
        .unwrap();
    assert!(st.success());
    r.advance("refs/heads/main");
    std::fs::rename(remote_dir(d.path()), d.path().join("pushed.git")).unwrap();
    std::fs::rename(&copy, remote_dir(d.path())).unwrap();

    let t_l = UnixMillis(t_prev.0 + 60_000);
    let now = UnixMillis(t_l.0 + 60_000);
    let (loc, _, _) = confirmed(Some(t_prev), None);
    fx.loc = Some(loc);
    let (res, facts) = fx.run_facts(None, now);
    assert!(
        matches!(res, Ok(Outcome::Committed { ref changes, .. }) if changes.is_empty()),
        "a quiet poll: {res:?}"
    );
    assert_eq!(fx.stored(), before);
    let facts = facts.expect("the plan ran");
    assert_ne!(facts.confirmed_at, t_l, "never the listing's start");
    assert_eq!(
        facts.confirmed_at, t_prev,
        "the last poll at or before the confirming listing"
    );
}

/// R83 test 12c: a quiet poll whose confirmation `t` lags the poll's start
/// by more than `confirm_lag_max` runs G before the advertisement, and a
/// passing G records `confirmed_at` = the poll's start. Within the bound
/// it makes no check and records `t`.
#[test]
fn a_lag_past_confirm_lag_max_forces_g() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    let (loc, _, _) = confirmed(None, None);
    fx.loc = Some(loc);
    assert_eq!(fx.changes(UnixMillis(10)).len(), 1);
    let lag = fx.cfg.confirm_lag_max;
    assert_eq!(lag, Duration::from_secs(3600), "the default");
    let lag_ms = i64::try_from(lag.as_millis()).unwrap();

    // Past the bound: G is forced, before the advertisement.
    let now = UnixMillis(10_000_000);
    let events: Events = Default::default();
    let adv = fx.adv.clone();
    let logging = LoggingAdv {
        inner: &adv,
        events: events.clone(),
    };
    let since = UnixMillis(now.0 - lag_ms - 1);
    let (loc, _, _) = confirmed(Some(since), Some(events.clone()));
    fx.loc = Some(loc);
    let (res, facts) = fx.run_facts(Some(&logging), now);
    assert!(matches!(res, Ok(Outcome::Committed { .. })), "{res:?}");
    assert_eq!(
        *events.lock().unwrap(),
        ["check", "advertise"],
        "past the bound, G runs before the advertisement"
    );
    assert_eq!(facts.unwrap().confirmed_at, now, "a passing G: the start");

    // Within the bound: no check, and `t` is recorded.
    let now = UnixMillis(20_000_000);
    events.lock().unwrap().clear();
    let since = UnixMillis(now.0 - lag_ms + 60_000);
    let (loc, calls, _) = confirmed(Some(since), Some(events.clone()));
    fx.loc = Some(loc);
    let (res, facts) = fx.run_facts(Some(&logging), now);
    assert!(matches!(res, Ok(Outcome::Committed { .. })), "{res:?}");
    assert_eq!(
        *events.lock().unwrap(),
        ["advertise"],
        "within the bound, a confirmed quiet poll makes no check"
    );
    assert!(calls.lock().unwrap().is_empty());
    assert_eq!(facts.unwrap().confirmed_at, since);
}

type AdvHook = Box<dyn Fn(usize, &mut Result<Advertisement, HostError>) + Send + Sync>;
type AdvBefore = Box<dyn Fn(usize) + Send + Sync>;

/// An advertiser with hooks around each call (`n` counts from 0): `before`
/// can change the remote, `after` can change the answer. Logs each call
/// into `events` when set.
struct HookAdv<'a> {
    inner: &'a GitAdvertiser,
    events: Option<Events>,
    n: Mutex<usize>,
    before: AdvBefore,
    after: AdvHook,
}

impl<'a> HookAdv<'a> {
    fn new(inner: &'a GitAdvertiser, events: Option<Events>) -> Self {
        Self {
            inner,
            events,
            n: Mutex::new(0),
            before: Box::new(|_| {}),
            after: Box::new(|_, _| {}),
        }
    }
    fn calls(&self) -> usize {
        *self.n.lock().unwrap()
    }
}

impl Advertiser for HookAdv<'_> {
    fn advertise(
        &self,
        remote: &GitRemote,
        cred: &GitCred,
        known: &std::sync::Arc<BTreeSet<String>>,
    ) -> Result<Advertisement, HostError> {
        let i = {
            let mut n = self.n.lock().unwrap();
            *n += 1;
            *n - 1
        };
        if let Some(e) = &self.events {
            e.lock().unwrap().push("advertise");
        }
        (self.before)(i);
        let mut r = self.inner.advertise(remote, cred, known);
        (self.after)(i, &mut r);
        r
    }
}

/// Swap the remote directory with `other` (both under `root`).
fn swap_remote(root: &Path, other: &str) {
    let orig = remote_dir(root);
    let aside = root.join("aside.git");
    let x = root.join(other);
    std::fs::rename(&orig, &aside).unwrap();
    std::fs::rename(&x, &orig).unwrap();
    std::fs::rename(&aside, &x).unwrap();
}

/// A copy of the remote directory as `name` under `root`.
fn copy_remote(root: &Path, name: &str) -> Remote {
    let to = root.join(name);
    let st = std::process::Command::new("cp")
        .arg("-R")
        .arg(remote_dir(root))
        .arg(&to)
        .status()
        .unwrap();
    assert!(st.success());
    Remote::init(&to)
}

/// A budget metering `rest` (`GetRepo`) and `git` (advertise, fetch)
/// apart, with `rest` and `git` calls of room left, for [`PerRepoCred`]
/// with `split_cost`. Nothing refills within a test. (A bucket's
/// capacity bounds a single charge, so room is made by spending.)
fn split_budget(rest: f64, git: f64) -> Budget {
    const CAP: f64 = 1e6;
    let b = |id: &str| crate::cost::Bucket {
        id: crate::error::BucketId(id.into()),
        kind: crate::cost::BucketKind::TokenBucket {
            capacity: CAP,
            refill_per_s: 1e-9,
        },
        source: crate::cost::LimitSource::Configured,
    };
    let mut budget = Budget::new(
        vec![b(crate::hosts::plain_git::BUCKET), b("rest"), b("git")],
        crate::cost::TierShares::default(),
        0.0,
    )
    .unwrap();
    for (id, room) in [("rest", rest), ("git", git)] {
        if room < CAP {
            budget
                .try_charge(Tier::WarmCold, &crate::cost::Cost::one(id, CAP - room), 0.0)
                .unwrap()
                .unwrap();
        }
    }
    budget
}

fn split_host(plain: &PlainGitHost) -> PerRepoCred<'_> {
    PerRepoCred {
        inner: plain,
        answer: Ok(None),
        calls: Mutex::new(0),
        skip: None,
        split_cost: true,
    }
}

fn rest_used(b: &mut Budget, now: UnixMillis) -> f64 {
    b.usage(
        &crate::error::BucketId("rest".into()),
        Tier::WarmCold,
        secs(now),
    )
}

fn transient<T: std::fmt::Debug>(r: &Result<T, ReconcileError>) -> bool {
    matches!(r, Err(ReconcileError::Host(HostError::Transient { .. })))
}

fn recent(now: UnixMillis) -> Option<UnixMillis> {
    Some(UnixMillis(now.0 - 60_000))
}

/// R83 test 1: a quiet poll with a fresh listing confirmation makes no
/// location check, and commits `confirmed_at` = the confirmation's time.
#[test]
fn a_confirmed_quiet_poll_spends_no_location_read() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    assert_eq!(fx.changes(UnixMillis(10)).len(), 1);
    let now = UnixMillis(10_000_000);
    let (loc, calls, _) = confirmed(recent(now), None);
    fx.loc = Some(loc);
    let (res, facts) = fx.run_facts(None, now);
    assert!(matches!(res, Ok(Outcome::Committed { .. })), "{res:?}");
    assert_eq!(calls.lock().unwrap().len(), 0, "no location read");
    assert_eq!(facts.unwrap().confirmed_at, recent(now).unwrap());
}

/// R83 test 2: without a confirmation, a quiet poll checks once, before
/// the advertisement, and `confirmed_at` is the poll's start.
#[test]
fn an_unconfirmed_quiet_poll_reads_once_before_the_advertisement() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    assert_eq!(fx.changes(UnixMillis(10)).len(), 1);
    let now = UnixMillis(10_000_000);
    let events: Events = Default::default();
    let inner = fx.adv.clone();
    let adv = HookAdv::new(&inner, Some(events.clone()));
    let (loc, _, _) = confirmed(None, Some(events.clone()));
    fx.loc = Some(loc);
    let (res, facts) = fx.run_facts(Some(&adv), now);
    assert!(matches!(res, Ok(Outcome::Committed { .. })), "{res:?}");
    assert_eq!(*events.lock().unwrap(), ["check", "advertise"]);
    assert_eq!(facts.unwrap().confirmed_at, now);
}

/// R83 test 3: a suspect repo (a failure since its last success) checks
/// before the advertisement even with a confirmation; a refusal there
/// means no advertisement.
#[test]
fn a_suspect_repo_checks_before_the_advertisement() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    assert_eq!(fx.changes(UnixMillis(10)).len(), 1);
    let mut row = crate::schedule::Scheduler::new(Default::default(), 1);
    row.add_repo(&fx.key, UnixMillis(10));
    let mut row = row.plan_failure(&fx.key, "x", UnixMillis(20)).unwrap();
    row.consecutive_failures = 1;
    fx.store.put_schedule(&row).unwrap();
    fx.cfg.attempts = 1;

    let now = UnixMillis(10_000_000);
    let events: Events = Default::default();
    let inner = fx.adv.clone();
    let adv = HookAdv::new(&inner, Some(events.clone()));
    let (loc, _, _) = confirmed(recent(now), Some(events.clone()));
    fx.loc = Some(loc);
    let (res, _) = fx.run_facts(Some(&adv), now);
    assert!(matches!(res, Ok(Outcome::Committed { .. })), "{res:?}");
    assert_eq!(events.lock().unwrap().first(), Some(&"check"));

    let (loc, _, _) = located(vec![Err(moved())], recent(now), None);
    fx.loc = Some(loc);
    let adv = HookAdv::new(&inner, None);
    let (res, _) = fx.run_facts(Some(&adv), UnixMillis(now.0 + 1));
    assert!(transient(&res), "{res:?}");
    assert_eq!(adv.calls(), 0, "refused before any advertisement");
}

/// R83 test 4 (with T-2): after a confirmed first poll the remote
/// directory is replaced by another repository X. With G skipped, the
/// one advertisement is X's; P refuses before the conflict deletes and
/// the fetch. Nothing is fetched or written, the confirmation is evicted,
/// and the retry runs G.
#[test]
fn a_turned_url_is_refused_before_any_fetch() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    r.advance("refs/heads/a");
    let mut fx = Fx::open(d.path());
    assert_eq!(fx.changes(UnixMillis(10)).len(), 2);
    let before = fx.stored();
    let m = MirrorHandle { dir: fx.mirror() };
    let mirror_before = fx.fetcher.local_tips(&m).unwrap();

    // X: other content, and `refs/heads/a/b`, which conflicts (directory
    // and file) with the mirror's `refs/heads/a` (T-2).
    let x = Remote::init(&d.path().join("x.git"));
    x.advance("refs/heads/main");
    let xab = x.advance("refs/heads/a/b");
    swap_remote(d.path(), "x.git");

    let now = UnixMillis(10_000_000);
    let events: Events = Default::default();
    let inner = fx.adv.clone();
    let adv = HookAdv::new(&inner, Some(events.clone()));
    let (loc, _, evicts) = located(
        vec![Err(moved()), Err(moved())],
        recent(now),
        Some(events.clone()),
    );
    fx.loc = Some(loc);
    let fetch_inner = fx.fetcher.clone();
    let counting = Counting {
        inner: &fetch_inner,
        fetches: Mutex::new(vec![]),
    };
    let (res, _) = fx.run_full(None, Some(&adv), Some(&counting), now);
    assert!(transient(&res), "{res:?}");
    assert_eq!(
        *events.lock().unwrap(),
        ["advertise", "check", "check"],
        "A, then P refuses; the retry runs G"
    );
    assert!(
        counting.fetches.lock().unwrap().is_empty(),
        "nothing fetched"
    );
    assert_eq!(fx.stored(), before, "store unchanged");
    assert_eq!(
        fx.fetcher.local_tips(&m).unwrap(),
        mirror_before,
        "mirror refs unchanged: the conflicting ref survives"
    );
    assert!(!connected(&m.dir, &xab), "no object of X");
    assert!(*evicts.lock().unwrap() >= 1, "evicted");
}

/// R83 test 5: a quiet attempt whose check refuses (order 2) keeps an
/// open object-check error, a ref-cap hold and a delete hold: the commit
/// would clear each, so §3.3's predicate puts the check before it.
#[test]
fn a_quiet_turned_poll_keeps_the_holds_and_the_sync_error() {
    let now = UnixMillis(10_000_000);

    // (a) An object-check error, then the remote reset to the stored tip.
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    let main = r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    assert_eq!(fx.changes(UnixMillis(10)).len(), 1);
    r.advance("refs/heads/main");
    let inner = fx.fetcher.clone();
    let refused = ObjectRefused { inner: &inner };
    assert!(fx.run_with(Some(&refused), None, UnixMillis(20)).is_err());
    assert!(fx.store.sync_error(&fx.key).unwrap().is_some());
    r.set("refs/heads/main", &main);
    fx.cfg.attempts = 1;
    let (loc, _, _) = located(vec![Err(moved())], recent(now), None);
    fx.loc = Some(loc);
    let (res, _) = fx.run_facts(None, now);
    assert!(transient(&res), "{res:?}");
    assert!(
        fx.store.sync_error(&fx.key).unwrap().is_some(),
        "the sync error is kept"
    );

    // (b) A ref-cap hold, then back under the cap at the stored names.
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    fx.adv.caps = AdvertCaps {
        max_refs: 2,
        ..AdvertCaps::default()
    };
    assert!(matches!(fx.run(UnixMillis(10)), Outcome::Committed { .. }));
    r.advance("refs/heads/n1");
    r.advance("refs/heads/n2");
    assert!(matches!(
        fx.run(UnixMillis(20)),
        Outcome::Committed { over_cap: true, .. }
    ));
    let hold = |fx: &Fx| fx.store.ref_state().unwrap()[&fx.key].sync_hold;
    assert!(hold(&fx).is_some());
    r.delete("refs/heads/n1");
    r.delete("refs/heads/n2");
    fx.cfg.attempts = 1;
    let (loc, _, _) = located(vec![Err(moved())], recent(now), None);
    fx.loc = Some(loc);
    let (res, _) = fx.run_facts(None, now);
    assert!(transient(&res), "{res:?}");
    assert!(hold(&fx).is_some(), "the ref-cap hold is kept");

    // (c) A delete hold, then the branch restored at its old oid.
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut olds = Vec::new();
    for i in 0..12 {
        olds.push(r.advance(&format!("refs/heads/b{i}")));
    }
    let mut fx = Fx::open(d.path());
    assert_eq!(fx.changes(UnixMillis(10)).len(), 13);
    for i in 0..11 {
        r.delete(&format!("refs/heads/b{i}"));
    }
    let Outcome::Committed { held, .. } = fx.run(UnixMillis(20)) else {
        panic!()
    };
    assert_eq!(held.len(), 11);
    for (i, o) in olds.iter().enumerate().take(11) {
        r.set(&format!("refs/heads/b{i}"), o);
    }
    fx.cfg.attempts = 1;
    let (loc, _, _) = located(vec![Err(moved())], recent(now), None);
    fx.loc = Some(loc);
    let (res, _) = fx.run_facts(None, now);
    assert!(transient(&res), "{res:?}");
    assert_eq!(
        fx.store.delete_holds(&fx.key).unwrap().len(),
        11,
        "the delete holds are kept"
    );
}

/// R83 test 6 (T-6): every read an attempt may need is reserved before
/// the fetch, all or nothing.
#[test]
fn reads_are_reserved_before_every_fetch() {
    let now = UnixMillis(10_000_000);
    let setup = || {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&remote_dir(d.path()));
        r.advance("refs/heads/main");
        let mut fx = Fx::open(d.path());
        assert_eq!(fx.changes(UnixMillis(10)).len(), 1);
        r.advance("refs/heads/main");
        fx.cfg.attempts = 1;
        (d, r, fx)
    };

    // G skipped, room for one `GetRepo`: P and the read after the fetch
    // do not both fit, so nothing is read and nothing is fetched.
    let (d, _r, mut fx) = setup();
    let plain = plain_host(d.path());
    let host = split_host(&plain);
    fx.budget = split_budget(1.0, 1e6);
    let (loc, calls, evicts) = confirmed(recent(now), None);
    fx.loc = Some(loc);
    let fi = fx.fetcher.clone();
    let counting = Counting {
        inner: &fi,
        fetches: Mutex::new(vec![]),
    };
    let (res, _) = fx.run_full(Some(&host), None, Some(&counting), now);
    assert!(matches!(res, Ok(Outcome::Deferred { .. })), "{res:?}");
    assert_eq!(calls.lock().unwrap().len(), 0, "no REST call");
    assert!(counting.fetches.lock().unwrap().is_empty(), "no fetch");
    // Review M-1: the denial is P's, so the confirmation is evicted.
    assert_eq!(*evicts.lock().unwrap(), 1, "a denied P evicts");

    // G ran, room for exactly G's read: deferred before the fetch.
    let (d, _r, mut fx) = setup();
    let plain = plain_host(d.path());
    let host = split_host(&plain);
    fx.budget = split_budget(1.0, 1e6);
    let (loc, calls, _) = confirmed(None, None);
    fx.loc = Some(loc);
    let fi = fx.fetcher.clone();
    let counting = Counting {
        inner: &fi,
        fetches: Mutex::new(vec![]),
    };
    let (res, _) = fx.run_full(Some(&host), None, Some(&counting), now);
    assert!(matches!(res, Ok(Outcome::Deferred { .. })), "{res:?}");
    assert_eq!(calls.lock().unwrap().len(), 1, "G only");
    assert!(counting.fetches.lock().unwrap().is_empty(), "no fetch");

    // The object-check return uses the reservation and charges no more:
    // P and the check after the fetch, two `GetRepo` in all.
    let (d, _r, mut fx) = setup();
    let plain = plain_host(d.path());
    let host = split_host(&plain);
    fx.budget = split_budget(1e6, 1e6);
    let (loc, calls, _) = confirmed(recent(now), None);
    fx.loc = Some(loc);
    let fi = fx.fetcher.clone();
    let refused = ObjectRefused { inner: &fi };
    let (res, _) = fx.run_full(Some(&host), None, Some(&refused), now);
    assert!(
        matches!(
            res,
            Err(ReconcileError::Host(HostError::ObjectCheck { .. }))
        ),
        "{res:?}"
    );
    assert_eq!(calls.lock().unwrap().len(), 2, "P and the check after");
    assert_eq!(rest_used(&mut fx.budget, now), 2.0, "the reservation only");

    // The quarantine return likewise.
    let (d, _r, mut fx) = setup();
    let plain = plain_host(d.path());
    let host = split_host(&plain);
    fx.budget = split_budget(1e6, 1e6);
    fx.fetcher.cfg.max_mirror_bytes = 1;
    let (loc, calls, _) = confirmed(recent(now), None);
    fx.loc = Some(loc);
    let (res, _) = fx.run_full(Some(&host), None, None, now);
    assert!(matches!(res, Ok(Outcome::Quarantined { .. })), "{res:?}");
    assert_eq!(calls.lock().unwrap().len(), 2, "P and the check after");
    assert_eq!(rest_used(&mut fx.budget, now), 2.0, "the reservation only");
}

/// R83 test 7 (T-4): attempt 1's advertisement fails `Transient`, so
/// attempt 2 runs G before advertising, confirmation or not.
#[test]
fn a_failed_attempt_runs_g_on_the_retry() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    assert_eq!(fx.changes(UnixMillis(10)).len(), 1);
    let now = UnixMillis(10_000_000);
    let events: Events = Default::default();
    let inner = fx.adv.clone();
    let mut adv = HookAdv::new(&inner, Some(events.clone()));
    adv.after = Box::new(|i, r| {
        if i == 0 {
            *r = Err(HostError::Transient {
                detail: "ls-remote failed".into(),
            });
        }
    });
    // Review L-1: `evict` keeps `since`, so G on attempt 2 comes from
    // the failed attempt, not from the eviction.
    let s = Scripted {
        since: Mutex::new(recent(now)),
        events: Some(events.clone()),
        evict_keeps_since: true,
        ..Default::default()
    };
    fx.loc = Some(Box::new(s));
    let (res, _) = fx.run_facts(Some(&adv), now);
    assert!(matches!(res, Ok(Outcome::Committed { .. })), "{res:?}");
    assert_eq!(
        *events.lock().unwrap(),
        ["advertise", "check", "advertise"],
        "G skipped on attempt 1, run on attempt 2"
    );
}

/// R83 test 8 (T-7): every check that does not end `Ok` evicts the
/// repo's confirmation once: G, P, 5a and 5c refusing, G deferred and G
/// throttled, and (review M-1) the reservation for P or for 5c denied
/// after G was skipped.
#[test]
fn every_non_ok_check_evicts() {
    let now = UnixMillis(10_000_000);
    let throttled = || HostError::Throttled {
        retry_after: Some(Duration::from_secs(30)),
        bucket: crate::error::BucketId("b".into()),
    };
    // (name, confirmation, answers, change: 0 none, 1 fetch, 2 delete, rest room)
    #[allow(clippy::type_complexity)]
    let cases: Vec<(&str, bool, Vec<Result<(), HostError>>, u8, f64)> = vec![
        ("G refuses", false, vec![Err(moved())], 0, 1e6),
        ("P refuses", true, vec![Err(moved())], 1, 1e6),
        ("5a refuses", false, vec![Ok(()), Err(moved())], 1, 1e6),
        ("5c refuses", false, vec![Ok(()), Err(moved())], 2, 1e6),
        ("G deferred", false, vec![], 0, 0.0),
        ("G throttled", false, vec![Err(throttled())], 0, 1e6),
        ("P reservation denied", true, vec![], 1, 1.0),
        ("5c reservation denied", true, vec![], 2, 0.0),
    ];
    for (name, conf, answers, change, rest) in cases {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&remote_dir(d.path()));
        r.advance("refs/heads/main");
        r.advance("refs/heads/other");
        let mut fx = Fx::open(d.path());
        assert_eq!(fx.changes(UnixMillis(10)).len(), 2);
        match change {
            1 => {
                r.advance("refs/heads/main");
            }
            2 => r.delete("refs/heads/other"),
            _ => {}
        }
        fx.cfg.attempts = 1;
        let plain = plain_host(d.path());
        let host = split_host(&plain);
        fx.budget = split_budget(rest, 1e6);
        let (loc, _, evicts) = located(answers, if conf { recent(now) } else { None }, None);
        fx.loc = Some(loc);
        let (res, _) = fx.run_full(Some(&host), None, None, now);
        assert!(
            !matches!(res, Ok(Outcome::Committed { .. })),
            "{name}: {res:?}"
        );
        assert_eq!(*evicts.lock().unwrap(), 1, "{name}: evicted once");
    }
}

/// R83 test 9 (T-8, H-1): X serves the advertisement only (it lacks two
/// of the original's branches, holds a policy-excluded name and points
/// `HEAD` at a branch the original lacks); the original serves the
/// checks, R and the fetch. Nothing derived from X is written.
#[test]
fn an_aba_writes_nothing_derived_from_x() {
    let now = UnixMillis(10_000_000);
    for fetch_path in [true, false] {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&remote_dir(d.path()));
        let main = r.advance("refs/heads/main");
        r.advance("refs/heads/b1");
        r.advance("refs/heads/b2");
        let mut fx = Fx::open(d.path());
        fx.policy = testkit::policy(r#"{"default": {"refs": {"exclude": ["refs/heads/wip/**"]}}}"#);
        assert_eq!(fx.changes(UnixMillis(10)).len(), 3);
        let before = fx.stored();
        let default_before = fx.store.repo(&fx.key).unwrap().unwrap().default_branch;

        // X: a copy without b1 and b2, with an excluded name; on the
        // fetch path also a branch only X has, which its HEAD names.
        let x = copy_remote(d.path(), "x.git");
        x.delete("refs/heads/b1");
        x.delete("refs/heads/b2");
        x.set("refs/heads/wip/x", &main);
        if fetch_path {
            x.advance("refs/heads/xonly");
            let st = lanternfish_core::git::git_cmd(&x.dir)
                .args(["symbolic-ref", "HEAD", "refs/heads/xonly"])
                .status()
                .unwrap();
            assert!(st.success());
        }

        fx.cfg.attempts = 1;
        let inner = fx.adv.clone();
        let root = d.path().to_path_buf();
        let mut adv = HookAdv::new(&inner, None);
        let r2 = root.clone();
        adv.before = Box::new(move |i| {
            if i == 0 {
                swap_remote(&r2, "x.git");
            }
        });
        adv.after = Box::new(move |i, _| {
            if i == 0 {
                swap_remote(&root, "x.git");
            }
        });
        let (loc, _, _) = confirmed(recent(now), None);
        fx.loc = Some(loc);
        let (res, _) = fx.run_facts(Some(&adv), now);
        let case = if fetch_path {
            "fetch path"
        } else {
            "no-fetch path"
        };
        assert_eq!(fx.stored(), before, "{case}: no tip deleted: {res:?}");
        assert!(
            !fx.store
                .dropped_refs(&fx.key)
                .unwrap()
                .iter()
                .any(|(n, _)| n == "refs/heads/wip/x"),
            "{case}: no dropped name of X"
        );
        assert_eq!(
            fx.store.repo(&fx.key).unwrap().unwrap().default_branch,
            default_before,
            "{case}: no default-branch move"
        );
        assert!(transient(&res), "{case}: {res:?}");
    }
}

/// R83 test 10: a real push between A and R fails the first attempt (the
/// advertisements differ); the retry (G ran) commits what is there now.
#[test]
fn a_push_between_a_and_r_retries_and_then_commits() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    r.advance("refs/heads/b");
    let mut fx = Fx::open(d.path());
    assert_eq!(fx.changes(UnixMillis(10)).len(), 2);
    r.advance("refs/heads/main");
    let now = UnixMillis(10_000_000);
    let inner = fx.adv.clone();
    let mut adv = HookAdv::new(&inner, None);
    let pusher = r.clone();
    let pushed: std::sync::Arc<Mutex<Option<String>>> = Default::default();
    let p2 = pushed.clone();
    adv.after = Box::new(move |i, _| {
        if i == 0 {
            *p2.lock().unwrap() = Some(pusher.advance("refs/heads/b"));
        }
    });
    let (loc, calls, _) = confirmed(recent(now), None);
    fx.loc = Some(loc);
    let (res, _) = fx.run_facts(Some(&adv), now);
    assert!(matches!(res, Ok(Outcome::Committed { .. })), "{res:?}");
    let b = pushed.lock().unwrap().clone().unwrap();
    assert_eq!(fx.stored()["refs/heads/b"], b, "the push is committed");
    assert_eq!(fx.stored(), r.refs());
    assert!(adv.calls() >= 3, "A and R on attempt 1, then attempt 2");
    assert!(!calls.lock().unwrap().is_empty());
    check_invariants(&fx.store, &fx.key);
}

/// R83 test 9b: on the fetch path, R mismatching means step 7 deletes no
/// mirror ref and `record_dropped` writes no row.
#[test]
fn r_runs_before_step_seven_and_record_dropped() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    let main = r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    fx.policy = testkit::policy(r#"{"default": {"refs": {"exclude": ["refs/heads/wip/**"]}}}"#);
    assert_eq!(fx.changes(UnixMillis(10)).len(), 1);
    // An orphan mirror ref step 7 would delete, a new excluded name
    // `record_dropped` would record, and a change to fetch.
    let m = MirrorHandle { dir: fx.mirror() };
    let st = lanternfish_core::git::git_cmd(&m.dir)
        .args(["update-ref", "refs/heads/orphan", &main])
        .status()
        .unwrap();
    assert!(st.success());
    r.set("refs/heads/wip/y", &main);
    r.advance("refs/heads/main");

    fx.cfg.attempts = 1;
    let inner = fx.adv.clone();
    let mut adv = HookAdv::new(&inner, None);
    adv.after = Box::new(|i, r| {
        if i == 1
            && let Ok(a) = r
        {
            a.head = Some("refs/heads/elsewhere".into());
        }
    });
    let now = UnixMillis(10_000_000);
    let (loc, _, _) = confirmed(None, None);
    fx.loc = Some(loc);
    let (res, _) = fx.run_facts(Some(&adv), now);
    assert!(transient(&res), "{res:?}");
    assert!(
        fx.fetcher
            .local_tips(&m)
            .unwrap()
            .contains_key("refs/heads/orphan"),
        "step 7 did not run"
    );
    assert!(
        fx.store.dropped_refs(&fx.key).unwrap().is_empty(),
        "record_dropped did not run"
    );
}

/// R83 test 9c: R's advertisement is part of the reservation. Room for
/// the reads and the fetch but not R defers before P, with no fetch. A
/// throttled R after a fetch drops the fetched refs and writes nothing.
#[test]
fn r_is_reserved_with_the_fetch() {
    let now = UnixMillis(10_000_000);
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    let old = r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    assert_eq!(fx.changes(UnixMillis(10)).len(), 1);
    r.advance("refs/heads/main");
    fx.cfg.attempts = 1;

    // git room for A and the fetch only.
    let plain = plain_host(d.path());
    let host = split_host(&plain);
    fx.budget = split_budget(1e6, 2.0);
    let (loc, calls, _) = confirmed(recent(now), None);
    fx.loc = Some(loc);
    let fi = fx.fetcher.clone();
    let counting = Counting {
        inner: &fi,
        fetches: Mutex::new(vec![]),
    };
    let (res, _) = fx.run_full(Some(&host), None, Some(&counting), now);
    assert!(matches!(res, Ok(Outcome::Deferred { .. })), "{res:?}");
    assert_eq!(calls.lock().unwrap().len(), 0, "deferred before P");
    assert!(counting.fetches.lock().unwrap().is_empty(), "no fetch");

    // R throttled after the fetch.
    fx.budget = testkit::budget(crate::hosts::plain_git::BUCKET);
    let inner = fx.adv.clone();
    let mut adv = HookAdv::new(&inner, None);
    adv.after = Box::new(|i, r| {
        if i == 1 {
            *r = Err(HostError::Throttled {
                retry_after: Some(Duration::from_secs(30)),
                bucket: crate::error::BucketId("b".into()),
            });
        }
    });
    let (loc, _, evicts) = confirmed(recent(now), None);
    fx.loc = Some(loc);
    let (res, _) = fx.run_facts(Some(&adv), UnixMillis(now.0 + 1));
    assert!(matches!(res, Ok(Outcome::Deferred { .. })), "{res:?}");
    assert_eq!(fx.stored()["refs/heads/main"], old, "nothing committed");
    let m = MirrorHandle { dir: fx.mirror() };
    assert!(
        fx.fetcher
            .local_tips(&m)
            .unwrap()
            .get("refs/heads/main")
            .is_none_or(|l| l.tip.oid.as_str() == old),
        "the fetched ref left the mirror"
    );
    assert_eq!(*evicts.lock().unwrap(), 1);
}

/// R83 review L-2: R refuses an advertisement that differs from the
/// first only in `over_cap`, or only in its invalid names. Nothing is
/// committed and the confirmation is evicted.
#[test]
fn r_compares_over_cap_and_invalid_names() {
    let now = UnixMillis(10_000_000);
    #[allow(clippy::type_complexity)]
    let cases: Vec<(&str, fn(&mut Advertisement))> = vec![
        ("over_cap only", |a| a.over_cap = !a.over_cap),
        ("an invalid name only", |a| {
            a.invalid
                .push(("refs/heads/bad..name".into(), DropReason::InvalidName))
        }),
    ];
    for (name, change) in cases {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&remote_dir(d.path()));
        let old = r.advance("refs/heads/main");
        let mut fx = Fx::open(d.path());
        assert_eq!(fx.changes(UnixMillis(10)).len(), 1);
        r.advance("refs/heads/main");
        fx.cfg.attempts = 1;
        let inner = fx.adv.clone();
        let mut adv = HookAdv::new(&inner, None);
        adv.after = Box::new(move |i, r| {
            if i == 1
                && let Ok(a) = r
            {
                change(a);
            }
        });
        let (loc, _, evicts) = confirmed(None, None);
        fx.loc = Some(loc);
        let (res, _) = fx.run_facts(Some(&adv), now);
        assert!(transient(&res), "{name}: {res:?}");
        assert_eq!(adv.calls(), 2, "{name}: A and R");
        assert_eq!(
            fx.stored()["refs/heads/main"],
            old,
            "{name}: nothing committed"
        );
        assert_eq!(*evicts.lock().unwrap(), 1, "{name}: evicted");
    }
}

/// R83 test 21 (T-5, M-3): attempt 1's advertisement fails, and attempt
/// 2's G is deferred by the budget. The repo is left unconfirmed, so the
/// next poll runs G before any advertisement.
#[test]
fn an_ls_remote_failure_then_a_deferred_g_leaves_the_repo_unconfirmed() {
    let d = tempfile::tempdir().unwrap();
    let r = Remote::init(&remote_dir(d.path()));
    r.advance("refs/heads/main");
    let mut fx = Fx::open(d.path());
    assert_eq!(fx.changes(UnixMillis(10)).len(), 1);
    let now = UnixMillis(10_000_000);
    let plain = plain_host(d.path());
    let host = split_host(&plain);
    fx.budget = split_budget(0.0, 1e6);
    let events: Events = Default::default();
    let inner = fx.adv.clone();
    let mut adv = HookAdv::new(&inner, Some(events.clone()));
    adv.after = Box::new(|i, r| {
        if i == 0 {
            *r = Err(HostError::Transient {
                detail: "ls-remote failed".into(),
            });
        }
    });
    let s = Scripted {
        since: Mutex::new(recent(now)),
        events: Some(events.clone()),
        ..Default::default()
    };
    let since = std::sync::Arc::new(s);
    struct Shared(std::sync::Arc<Scripted>);
    impl GitLocation for Shared {
        fn confirm_location(&self, r: &RepoMeta, u: &str) -> Result<(), HostError> {
            self.0.confirm_location(r, u)
        }
        fn confirmed_since(&self, r: &RepoMeta, u: &str) -> Option<UnixMillis> {
            self.0.confirmed_since(r, u)
        }
        fn evict(&self, r: &RepoMeta) {
            self.0.evict(r)
        }
    }
    fx.loc = Some(Box::new(Shared(since.clone())));
    let (res, _) = fx.run_full(Some(&host), Some(&adv), None, now);
    assert!(matches!(res, Ok(Outcome::Deferred { .. })), "{res:?}");
    assert_eq!(
        *events.lock().unwrap(),
        ["advertise"],
        "G deferred, no check"
    );
    assert_eq!(
        *since.since.lock().unwrap(),
        None,
        "the confirmation is evicted"
    );

    // The next poll runs G first.
    events.lock().unwrap().clear();
    fx.budget = testkit::budget(crate::hosts::plain_git::BUCKET);
    let adv = HookAdv::new(&inner, Some(events.clone()));
    let (res, _) = fx.run_facts(Some(&adv), UnixMillis(now.0 + 1));
    assert!(matches!(res, Ok(Outcome::Committed { .. })), "{res:?}");
    assert_eq!(*events.lock().unwrap(), ["check", "advertise"]);
}

/// R116: a location check whose answer is malformed JSON quoting a value
/// from the host's body (its own repo record). The error the reconcile
/// returns (`TickReport.failed`, which the daemon logs verbatim as
/// `reconcile_failed`'s `error`) and the stored `schedule.last_error` (read
/// by the startup reports) never carry that value: each adapter's JSON
/// error keeps serde's category, line and column only.
#[test]
fn a_malformed_location_answer_quotes_nothing_from_the_body() {
    const CANARY: &str = "CANARY-R116-repo-record-value";
    /// A location check that reads its answer with a real adapter's
    /// `parse_json` (each host's is checked in `hosts::tests`).
    struct BadBody(&'static str);
    impl GitLocation for BadBody {
        fn confirm_location(&self, _repo: &RepoMeta, _url: &str) -> Result<(), HostError> {
            let r = crate::http::Response {
                status: 200,
                headers: vec![],
                body: format!("{{\"id\": \"{CANARY}\"}}").into_bytes(),
            };
            #[derive(serde::Deserialize)]
            #[allow(dead_code)]
            struct Repo {
                id: u64,
            }
            match self.0 {
                "github" => crate::hosts::github::parse_json::<Repo>(&r, "/repositories/1"),
                "gitea" => crate::hosts::gitea::parse_json::<Repo>(&r, "/api/v1/repositories/1"),
                "bbcloud" => crate::hosts::bbcloud::parse_json::<Repo>(&r, "/2.0/repositories/x"),
                _ => unreachable!(),
            }
            .map(|_| ())
        }
    }
    for host in ["github", "gitea", "bbcloud"] {
        let d = tempfile::tempdir().unwrap();
        let r = Remote::init(&remote_dir(d.path()));
        r.advance("refs/heads/main");
        let fx = Fx::open(d.path());
        let loc = BadBody(host);
        let now = UnixMillis(1_000_000);
        let mut lp = crate::driver::SyncLoop {
            reconciler: Reconciler {
                host: &fx.host,
                identity: &fx.ident,
                policy: &fx.policy,
                advertiser: &fx.adv,
                fetcher: &fx.fetcher,
                cred: GitCred::none(),
                cfg: fx.cfg,
                hook: None,
                pr_sources: None,
                location: Some(&loc),
            },
            scheduler: crate::schedule::Scheduler::new(
                crate::schedule::ScheduleConfig::default(),
                7,
            ),
            budget: testkit::budget(crate::hosts::plain_git::BUCKET),
        };
        let mut store = fx.store;
        lp.load(&store, now).unwrap();
        let mut report = crate::driver::TickReport::default();
        lp.run_one(
            &mut store,
            &fx.key,
            ChangeCause::Poll,
            Tier::WarmCold,
            now,
            &mut report,
        )
        .unwrap();
        let failed: Vec<String> = report.failed.into_iter().map(|(_, e)| e).collect();
        assert_eq!(failed.len(), 1, "{host}: {failed:?}");
        let row = store
            .schedule_rows_for_host(&host_id())
            .unwrap()
            .into_iter()
            .find(|r| r.repo == fx.key)
            .expect("schedule row");
        let stored = row.last_error.clone().expect("last_error");
        for text in [&failed[0], &stored] {
            assert!(!text.contains(CANARY), "{host}: {text}");
            assert!(
                text.contains("bad JSON (data at line 1 column"),
                "{host}: {text}"
            );
        }
    }
}

/// A tag name of exactly `len` bytes, split into 200-byte path
/// components so a files-backend mirror can store it (no component over
/// `NAME_MAX`).
fn long_tag_name(len: usize) -> String {
    let mut name = String::from("refs/tags/");
    while len - name.len() > 255 {
        name.push_str(&"t".repeat(200));
        name.push('/');
    }
    name.push_str(&"t".repeat(len - name.len()));
    assert_eq!(name.len(), len);
    name
}

/// R117 review L4: annotated tags whose names are at or near `max_name`
/// (1024 bytes) each reach the stored state at their peeled commit, or are
/// counted as unnameable; none is silently absent or left unpeeled. A tag
/// of 1022..=1024 bytes has a peeled `^{}` line over `max_name`.
#[test]
fn tags_near_max_name_keep_their_peeled_commit() {
    let d = tempfile::tempdir().unwrap();
    // Reftable: as loose files under the tempdir these refs' paths pass
    // macOS `PATH_MAX` (1,024 bytes) and git cannot create the tags.
    let r = Remote::init_reftable(&remote_dir(d.path()));
    let main = r.advance("refs/heads/main");
    let mut tags = BTreeMap::new();
    for len in 1021..=1025 {
        let name = long_tag_name(len);
        tags.insert(len, (name.clone(), r.annotated_tag(&name, &main)));
    }
    let mut fx = Fx::open(d.path());
    assert_eq!(fx.adv.caps.max_name, 1024);

    // The advertisement: every tag up to 1024 bytes with its peeled
    // commit, the 1025-byte one counted as unnameable.
    let meta = fx.host.metas()[0].clone();
    let remote = fx.host.git_remote(&meta, &fx.ident).unwrap();
    let adv = fx
        .adv
        .advertise(&remote, &GitCred::none(), &Default::default())
        .unwrap();
    assert_eq!(adv.unnameable, 1, "{adv:?}");
    for (len, (name, oid)) in &tags {
        let tip = adv.tips.iter().find(|t| &t.name == name);
        if *len > 1024 {
            assert!(tip.is_none(), "{len}");
            continue;
        }
        let tip = tip.unwrap_or_else(|| panic!("{len}: not advertised"));
        assert_eq!(tip.oid.as_str(), oid, "{len}");
        assert_eq!(
            tip.peeled.as_ref().map(Oid::as_str),
            Some(main.as_str()),
            "{len}: advertised without its peeled commit"
        );
    }

    // Reconcile stores each at its peeled commit, drops none.
    let ch = fx.changes(UnixMillis(10));
    let got = by_ref(&ch);
    let tips = fx.store.ref_tips(&fx.key).unwrap();
    for (len, (name, oid)) in &tags {
        if *len > 1024 {
            assert!(
                !got.contains_key(name.as_str()) && !tips.contains_key(name),
                "{len}"
            );
            continue;
        }
        let t = tips
            .get(name)
            .unwrap_or_else(|| panic!("{len}: not stored"));
        assert_eq!(t.oid.as_str(), oid, "{len}");
        assert_eq!(t.commit().as_str(), main, "{len}");
    }
    assert!(fx.store.dropped_refs(&fx.key).unwrap().is_empty());
    check_invariants(&fx.store, &fx.key);

    // Idempotent: the next poll fetches nothing and changes nothing (a
    // tag advertised without its peeled commit never equals its stored
    // tip, so it would be fetched again on every poll).
    let inner = fx.fetcher.clone();
    let c = Counting {
        inner: &inner,
        fetches: Mutex::new(vec![]),
    };
    match fx.run_with(Some(&c), None, UnixMillis(20)).unwrap() {
        Outcome::Committed { changes, .. } => assert!(changes.is_empty(), "{changes:?}"),
        o => panic!("{o:?}"),
    }
    assert!(c.fetches.lock().unwrap().is_empty(), "{:?}", c.fetches);
}
