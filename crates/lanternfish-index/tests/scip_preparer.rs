//! The preparer: from the store and the served commits to staged files and
//! the request of the next publish.

mod common;

use std::cell::Cell;
use std::fs;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use common::{ref_at, repo_entry, tree_commit};
use lanternfish_core::{BlobKey, Manifest, SkipRules};
use lanternfish_index::SpikeEngine;
use lanternfish_index::limits::BuildOpts;
use lanternfish_index::scip::preparer::{
    Eligible, Kept, Pass, Served, StorePreparer, indexes_read_for_test,
};
use lanternfish_index::scip::publish::{Published, Publisher, Request, STAGING_DIR};
use lanternfish_index::scip::table::{self, LogKind, LogRecord, Opened, Table};
use lanternfish_index::scip::{Label, Limits, Listing, View};
use lanternfish_index::snapshot::read_record;
use lanternfish_index::update::update_with_scip;
use lanternfish_nav::scip_store::{DirStore, MAX_COMMIT_ENTRIES, StoreError};

#[path = "common/scip_index.rs"]
mod scip_index;
use scip_index::{DEF, SYM, Tree, UTF8, doc, file_indexes, index_by, occ, place, store};

const A: &str = "synth/a";
const B: &str = "synth/b";

// ----------------------------------------------------------------- helpers

/// Two repositories with three commits each, each commit on a branch of its
/// own; an index directory, and a store.
struct Fx {
    t: tempfile::TempDir,
    dir: PathBuf,
    /// By repository: (commit, root tree).
    commits: [Vec<(String, String)>; 2],
    _store: tempfile::TempDir,
    store: DirStore,
    tree: Tree,
}

/// A commit of the fixture: the repository's number and its own.
type At = (usize, usize);

impl Fx {
    fn new() -> Fx {
        let t = tempfile::tempdir().unwrap();
        let commits = ["a", "b"].map(|repo| {
            let mirror = t.path().join(format!("{repo}.git"));
            let commit = |n: usize| {
                let own = format!("{repo}{n}");
                let files: [(&str, &[u8]); 3] = [
                    ("a.go", b"func Open() {}\n"),
                    ("use.go", b"x.Open()\n"),
                    (&own, own.as_bytes()),
                ];
                tree_commit(&mirror, &format!("refs/heads/{n}"), &files)
            };
            (0..3).map(commit).collect()
        });
        let (s, store) = store();
        Fx {
            dir: t.path().join("ix"),
            t,
            commits,
            _store: s,
            store,
            tree: Tree::new(&[("a.go", b"func Open() {}\n"), ("use.go", b"x.Open()\n")]),
        }
    }

    fn commit(&self, (repo, n): At) -> &str {
        &self.commits[repo][n].0
    }

    /// File an index for the commit, whose bytes are of `tool`.
    fn file(&self, at: At, tool: &str) {
        let bytes = index_by(
            tool,
            &[
                doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)]),
                doc("use.go", UTF8, &[occ(&[0, 2, 6], SYM, 0)]),
            ],
        );
        let repo = [A, B][at.0];
        file_indexes(
            &self.store,
            repo,
            self.commit(at),
            &[("x.scip", "", &bytes)],
        );
    }

    /// The commit's directory in the store.
    fn filed(&self, at: At) -> PathBuf {
        let repo = [A, B][at.0].replace('/', "%2F");
        self.store.root().join(repo).join(self.commit(at))
    }

    /// The commits have an index, and are served with it.
    fn served(&self, publisher: &Publisher, of: &[At]) {
        for at in of {
            self.file(*at, "tool");
        }
        let mut preparer = self.preparer(publisher);
        let pass = preparer.pass(&self.eligible(of), &mut self.files());
        whole(self.publish(quiet(pass)));
        assert_eq!(self.labels(), of);
    }

    /// The files of its commits, for a pass.
    fn files(&self) -> Files<'_> {
        Files {
            fx: self,
            prepared: Vec::new(),
            during: None,
            before_index: None,
        }
    }

    fn preparer<'p>(&self, publisher: &'p Publisher) -> StorePreparer<'p> {
        StorePreparer::new(self.store.clone(), publisher, 0)
    }

    fn eligible(&self, of: &[At]) -> Vec<Eligible> {
        let each = of.iter().map(|at| Eligible {
            repo: [A, B][at.0].into(),
            commit: self.commit(*at).into(),
            listing: *self.tree.listing.identity(),
            ref_name: format!("refs/heads/{}", at.1),
        });
        each.collect()
    }

    fn manifest(&self) -> Manifest {
        let repos = [(A, "a.git"), (B, "b.git")].into_iter().zip(&self.commits);
        let repos = repos.map(|((repo, mirror), commits)| {
            let names = ["refs/heads/main", "refs/heads/1", "refs/heads/2"];
            let refs = names.iter().zip(commits).map(|(name, c)| ref_at(name, c));
            repo_entry(repo, &self.t.path().join(mirror), refs.collect())
        });
        let mut m = Manifest {
            format_version: 1,
            tier: "scip".into(),
            repos: repos.collect(),
        };
        m.sort();
        m
    }

    /// Publish as the first build or as an update.
    fn publish(&self, request: Request) -> Published {
        let m = self.manifest();
        if read_record(&self.dir).unwrap().is_none() {
            let mut engine = SpikeEngine::legacy_d2();
            return engine
                .index_with_scip(&m, &self.dir, Some(request))
                .unwrap()
                .1;
        }
        let (rules, opts) = (&SkipRules::LEGACY_D2, BuildOpts::default());
        let made = update_with_scip(&self.dir, &m, rules, &opts, None, Some(request));
        made.unwrap().unwrap().1
    }

    /// Which commits have their label, in order.
    fn labels(&self) -> Vec<At> {
        let rec = read_record(&self.dir).unwrap().unwrap();
        let table = match Table::serving(&self.dir, &rec) {
            Opened::On(table) => table,
            Opened::Off(_) => return Vec::new(),
        };
        let all = (0..2).flat_map(|repo| (0..3).map(move |n| (repo, n)));
        let has = |at: &At| {
            let view = View::new([A, B][at.0], self.commit(*at), &self.tree.listing);
            let (commit, event) = table.commit(view);
            assert!(event.is_none());
            let Some(commit) = commit else {
                return false;
            };
            let (label, event) = table::lookup(&commit, view, "use.go", 2..6);
            assert!(event.is_none());
            assert_eq!(label, Label::Places(vec![place("a.go", 5..9)]));
            true
        };
        all.filter(has).collect()
    }
}

/// The served commits' files.
struct Files<'a> {
    fx: &'a Fx,
    /// The commits whose listing was asked for, in order.
    prepared: Vec<At>,
    /// Done once, while a commit is prepared.
    during: Option<Box<dyn FnOnce() + 'a>>,
    /// Done before a commit's index is read, which is the next read then.
    before_index: Option<Box<dyn Fn(At) + 'a>>,
}

impl Served for Files<'_> {
    type Blob = Cursor<Vec<u8>>;

    fn listing(&mut self, of: &Eligible) -> anyhow::Result<Listing> {
        let repo = usize::from(of.repo == B);
        let commits = &self.fx.commits[repo];
        let n = commits.iter().position(|c| c.0 == of.commit).unwrap();
        self.prepared.push((repo, n));
        if let Some(before) = &self.before_index {
            before((repo, n));
        }
        Ok(self.fx.tree.listing.clone())
    }

    fn blob(&mut self, _: &Eligible, id: &BlobKey) -> anyhow::Result<Self::Blob> {
        if let Some(during) = self.during.take() {
            during();
        }
        Ok(Cursor::new(self.fx.tree.blobs[id].clone()))
    }
}

fn start(dir: &Path) -> Publisher {
    let (publisher, event) = Publisher::start(dir);
    assert!(event.is_none());
    publisher
}

/// What the operator is told of a pass, but for what was staged, and its
/// request.
fn told(pass: Pass<'_>) -> (Vec<LogRecord>, Request<'_>) {
    let events = pass.events.into_iter().map(|e| e.for_log());
    let events = events.filter(|e| e.kind != LogKind::Staged);
    (events.collect(), pass.request.expect("no request"))
}

/// The request of a pass that had nothing to complain of.
#[track_caller]
fn quiet(pass: Pass<'_>) -> Request<'_> {
    let (events, request) = told(pass);
    let events: Vec<_> = events.iter().map(LogRecord::text).collect();
    assert_eq!(events, [""; 0]);
    request
}

/// That all of it was published.
#[track_caller]
fn whole(published: Published) {
    assert!(published.repair.is_none());
    let events = published.events.into_iter().map(|e| e.for_log());
    let events: Vec<_> = events.map(|e| e.text().to_string()).collect();
    assert_eq!(events, [""; 0]);
}

/// How many files are staged.
fn staged(fx: &Fx) -> usize {
    fs::read_dir(fx.dir.join(STAGING_DIR)).map_or(0, |d| d.count())
}

/// The bytes of the files that are staged.
fn staged_bytes(dir: &Path) -> u64 {
    let entries = fs::read_dir(dir.join(STAGING_DIR)).into_iter().flatten();
    entries.map(|e| e.unwrap().metadata().unwrap().len()).sum()
}

/// The kind and the text of each event.
fn texts(events: &[LogRecord]) -> Vec<(LogKind, &str)> {
    events.iter().map(|e| (e.kind, e.text())).collect()
}

/// The one event there is, of this kind and with `what` in its text.
#[track_caller]
fn one(events: &[LogRecord], kind: LogKind, what: &str) {
    let texts = texts(events);
    let is_it = texts.len() == 1 && texts[0].0 == kind && texts[0].1.contains(what);
    assert!(is_it, "{texts:?}");
}

thread_local! {
    static NO_LINKS: Cell<bool> = const { Cell::new(false) };
}

fn link(from: &Path, to: &Path) -> io::Result<()> {
    match NO_LINKS.get() {
        true => Err(io::Error::from_raw_os_error(libc::EPERM)),
        false => fs::hard_link(from, to),
    }
}

// ------------------------------------------------------------------- tests

#[test]
fn a_pass_prepares_one_index_at_a_time_and_builds_the_request() {
    let fx = Fx::new();
    fx.file((0, 0), "a");
    fx.file((1, 0), "b");
    let publisher = start(&fx.dir);
    let mut preparer = fx.preparer(&publisher);
    let pass = preparer.pass(&fx.eligible(&[(0, 0), (1, 0), (1, 1)]), &mut fx.files());
    assert_eq!(staged(&fx), 2);
    whole(fx.publish(quiet(pass)));
    assert_eq!(fx.labels(), [(0, 0), (1, 0)]);
    assert_eq!(staged(&fx), 0);
}

/// One commit of each repository at a time: the first has three, the second
/// one.
#[test]
fn repositories_are_prepared_in_turn() {
    let fx = Fx::new();
    let all = [(0, 0), (0, 1), (0, 2), (1, 0)];
    for at in all {
        fx.file(at, "tool");
    }
    let publisher = start(&fx.dir);
    let mut files = fx.files();
    // Given for two refs, one is prepared once.
    let mut eligible = fx.eligible(&all);
    eligible.extend(fx.eligible(&[(0, 0)]));
    eligible[4].ref_name = "refs/heads/another".into();
    let pass = fx.preparer(&publisher).pass(&eligible, &mut files);
    assert_eq!(files.prepared, [(0, 0), (1, 0), (0, 1), (0, 2)]);
    whole(fx.publish(quiet(pass)));
    assert_eq!(fx.labels(), all);
}

/// The staging directory is held meanwhile, and no lock of the index.
#[test]
fn a_publish_can_run_while_a_pass_prepares() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    fx.file((0, 0), "tool");
    let mut preparer = fx.preparer(&publisher);
    let first = quiet(preparer.pass(&fx.eligible(&[(0, 0)]), &mut fx.files()));
    fx.file((1, 0), "tool");
    let mut files = fx.files();
    files.during = Some(Box::new(|| {
        let staging = fs::File::open(fx.dir.join(STAGING_DIR)).unwrap();
        assert!(staging.try_lock().is_err());
        whole(fx.publish(first));
        assert_eq!(fx.labels(), [(0, 0)]);
    }));
    let pass = preparer.pass(&fx.eligible(&[(0, 0), (1, 0)]), &mut files);
    assert!(files.during.is_none());
    whole(fx.publish(quiet(pass)));
    assert_eq!(fx.labels(), [(0, 0), (1, 0)]);
    assert_eq!(staged(&fx), 0);
}

/// The commit has no row when the pass begins, and cannot be looked at any more
/// when it ends. Nor is anything lost when the table cannot be read by then.
#[test]
fn a_row_that_was_published_during_a_pass_is_kept() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let both = [(0, 0), (1, 0)];
    let (mut preparer, commit) = failing(&fx, &publisher);
    fx.file((0, 0), "tool");
    let first = quiet(preparer.pass(&fx.eligible(&both), &mut fx.files()));
    fx.file((1, 0), "tool");
    let (current, away) = (fx.dir.join("CURRENT"), fx.t.path().join("away"));
    let mut files = fx.files();
    files.during = Some(Box::new(|| {
        whole(fx.publish(first));
        *commit.lock().unwrap() = fx.commit((0, 0)).into();
    }));
    let (events, request) = told(preparer.pass(&fx.eligible(&both), &mut files));
    one(&events, LogKind::NotPrepared, "too many open files");
    whole(fx.publish(request));
    assert_eq!(fx.labels(), both);

    commit.lock().unwrap().clear();
    let other = index_by("tool", &[doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)])]);
    file_indexes(&fx.store, A, fx.commit((0, 1)), &[("x.scip", "", &other)]);
    let all = fx.eligible(&[(0, 0), (0, 1), (1, 0)]);
    let mut files = fx.files();
    files.during = Some(Box::new(|| {
        fs::rename(&current, &away).unwrap();
        std::os::unix::fs::symlink(&current, &current).unwrap();
    }));
    let pass = preparer.pass(&all, &mut files);
    assert!(pass.request.is_none());
    fs::remove_file(&current).unwrap();
    fs::rename(&away, &current).unwrap();
    let before = indexes_read_for_test();
    whole(fx.publish(quiet(preparer.pass(&all, &mut fx.files()))));
    assert_eq!((indexes_read_for_test(), staged(&fx)), (before, 0));
}

#[test]
fn a_withdrawn_index_is_given_up() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let both = fx.eligible(&[(0, 0), (1, 0)]);
    fx.served(&publisher, &[(0, 0), (1, 0)]);
    fs::remove_dir_all(fx.filed((0, 0))).unwrap();
    let mut preparer = fx.preparer(&publisher);
    drop(quiet(preparer.pass(&both, &mut fx.files())));
    whole(fx.publish(quiet(preparer.pass(&both, &mut fx.files()))));
    assert_eq!(fx.labels(), [(1, 0)]);

    // One that was staged and not yet published.
    fx.file((0, 0), "tool");
    drop(quiet(preparer.pass(&both, &mut fx.files())));
    assert_eq!(staged(&fx), 1);
    // After one pass that finds no manifest the file stays.
    let manifest = fx.filed((0, 0)).join("index.json");
    fs::remove_file(manifest).unwrap();
    let (events, request) = told(preparer.pass(&both, &mut fx.files()));
    one(&events, LogKind::NotPrepared, "NoManifest");
    whole(fx.publish(request));
    assert_eq!((staged(&fx), fx.labels()), (1, vec![(1, 0)]));
    fs::remove_dir_all(fx.filed((0, 0))).unwrap();
    // Of a publish that fails nothing is handed back: it is given up again.
    for _ in 0..2 {
        drop(quiet(preparer.pass(&both, &mut fx.files())));
        assert_eq!(staged(&fx), 1);
    }
    whole(fx.publish(quiet(preparer.pass(&both, &mut fx.files()))));
    assert_eq!(staged(&fx), 0);
    assert_eq!(fx.labels(), [(1, 0)]);
}

/// The request is of what the store has when it is made.
#[test]
fn what_changes_while_a_pass_prepares_is_not_asked_for() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = [(0, 0), (0, 1), (1, 0)];
    fx.served(&publisher, &[(0, 0)]);
    fx.file((0, 1), "tool");
    fx.file((1, 0), "tool");
    let mut files = fx.files();
    files.during = Some(Box::new(|| {
        fs::remove_dir_all(fx.filed((0, 0))).unwrap();
        fx.file((0, 1), "another");
    }));
    let mut preparer = fx.preparer(&publisher);
    whole(fx.publish(quiet(preparer.pass(&fx.eligible(&all), &mut files))));
    // The first was not found once: that withdraws nothing yet.
    assert_eq!(fx.labels(), [(0, 0), (1, 0)]);
    let pass = preparer.pass(&fx.eligible(&all), &mut fx.files());
    whole(fx.publish(quiet(pass)));
    assert_eq!(fx.labels(), [(0, 1), (1, 0)]);
}

#[test]
fn an_empty_index_list_withdraws_at_once() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    fx.served(&publisher, &[(0, 0), (1, 0)]);
    fs::remove_file(fx.filed((0, 0)).join("x.scip")).unwrap();
    file_indexes(&fx.store, A, fx.commit((0, 0)), &[]);
    let both = fx.eligible(&[(0, 0), (1, 0)]);
    let pass = fx.preparer(&publisher).pass(&both, &mut fx.files());
    whole(fx.publish(quiet(pass)));
    assert_eq!(fx.labels(), [(1, 0)]);
}

/// It is no manifest of the commit: nothing is made from it, and it withdraws
/// nothing.
#[test]
fn a_manifest_for_another_commit_is_not_used() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = [(0, 0), (0, 1), (1, 0)];
    fx.served(&publisher, &all[..1]);
    fx.file((0, 1), "tool");
    fx.file((1, 0), "tool");
    let copy = |from: At, to: At| {
        let manifest = fx.filed(from).join("index.json");
        fs::copy(manifest, fx.filed(to).join("index.json")).unwrap();
    };
    copy((0, 1), (0, 0));
    copy((1, 0), (0, 1));
    let mut preparer = fx.preparer(&publisher);
    let before = indexes_read_for_test();
    let (events, request) = told(preparer.pass(&fx.eligible(&all), &mut fx.files()));
    let texts = texts(&events);
    assert_eq!(texts.len(), 2);
    assert!(texts[0].1.contains("another commit"), "{texts:?}");
    assert!(texts[1].1.contains("another repository"), "{texts:?}");
    assert_eq!(indexes_read_for_test(), before + 1);
    whole(fx.publish(request));
    assert_eq!(fx.labels(), [(0, 0), (1, 0)]);
}

/// A preparer, and the commit that cannot be looked at as long as it is set.
fn failing<'p>(fx: &Fx, publisher: &'p Publisher) -> (StorePreparer<'p>, Arc<Mutex<String>>) {
    let mut preparer = fx.preparer(publisher);
    let commit = Arc::new(Mutex::new(String::new()));
    let is_it = commit.clone();
    preparer.set_failing_for_test(move |commit| {
        let fails = *is_it.lock().unwrap() == commit;
        fails.then(|| StoreError::Io("too many open files".into()))
    });
    (preparer, commit)
}

/// However often, and also when the store has something else by then.
#[test]
fn a_read_error_keeps_the_row() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let both = [(0, 0), (1, 0)];
    fx.served(&publisher, &both);
    let (mut preparer, commit) = failing(&fx, &publisher);
    *commit.lock().unwrap() = fx.commit((0, 0)).into();
    fx.file((0, 0), "another");
    for _ in 0..3 {
        let (events, request) = told(preparer.pass(&fx.eligible(&both), &mut fx.files()));
        one(&events, LogKind::NotPrepared, "too many open files");
        whole(fx.publish(request));
        assert_eq!(fx.labels(), both);
    }
}

/// A bad manifest, one that is too large, a file that is not all there or not
/// at all, one that is not listed, and too many entries.
#[test]
fn a_waiting_commit_keeps_the_row() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let both = [(0, 0), (1, 0)];
    fx.served(&publisher, &both);
    let mut preparer = fx.preparer(&publisher);
    let filed = fx.filed((0, 0));
    let manifest = filed.join("index.json");
    let whole_one = fs::read(&manifest).unwrap();
    let mut keeps = |why: &str| {
        for _ in 0..2 {
            let (events, request) = told(preparer.pass(&fx.eligible(&both), &mut fx.files()));
            one(&events, LogKind::NotPrepared, why);
            whole(fx.publish(request));
            assert_eq!(fx.labels(), both);
        }
    };
    fs::write(&manifest, &whole_one[..whole_one.len() / 2]).unwrap();
    keeps("not a manifest");
    fs::write(&manifest, vec![b' '; (1 << 20) + 1]).unwrap();
    keeps("too large");
    fs::write(&manifest, &whole_one).unwrap();
    fs::write(filed.join("x.scip"), b"not all").unwrap();
    keeps("NotWhole");
    fs::remove_file(filed.join("x.scip")).unwrap();
    keeps("NotWhole");
    fs::write(filed.join("y.scip"), b"another").unwrap();
    keeps("Unlisted");
    for n in 0..MAX_COMMIT_ENTRIES {
        fs::write(filed.join(n.to_string()), b"").unwrap();
    }
    keeps("TooManyEntries");
}

/// The commit's directory stays. A new manifest that is being written has
/// another name until it is whole; the old one is there meanwhile.
#[test]
fn a_deleted_manifest_withdraws_after_two_passes_running() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let both = [(0, 0), (1, 0)];
    fx.served(&publisher, &both);
    let mut preparer = fx.preparer(&publisher);
    let filed = fx.filed((0, 0));
    let (manifest, away) = (filed.join("index.json"), fx.t.path().join("away"));
    let mut pass = |why: &[&str]| {
        let (told, request) = told(preparer.pass(&fx.eligible(&both), &mut fx.files()));
        let texts = texts(&told);
        assert_eq!(texts.len(), why.len(), "{texts:?}");
        assert!(texts.iter().zip(why).all(|(t, why)| t.1.contains(why)));
        whole(fx.publish(request));
        fx.labels()
    };
    fs::write(filed.join("index.json.new"), b"{").unwrap();
    assert_eq!([pass(&[]), pass(&[])], [both, both]);
    fs::rename(&manifest, &away).unwrap();
    assert_eq!(pass(&["NoManifest"]), both);
    // It is back.
    fs::rename(&away, &manifest).unwrap();
    assert_eq!(pass(&[]), both);
    fs::rename(&manifest, &away).unwrap();
    assert_eq!(pass(&["NoManifest"]), both);
    // Another waiting state is no missing manifest.
    fs::write(&manifest, b"{").unwrap();
    assert_eq!(pass(&["not a manifest"]), both);
    fs::remove_file(&manifest).unwrap();
    assert_eq!(pass(&["NoManifest"]), both);
    assert_eq!(pass(&["NoManifest"]), [(1, 0)]);
    assert!(filed.join("x.scip").is_file());
}

/// And whatever else is seen of the commit in between starts the count anew.
#[test]
fn a_missing_directory_withdraws_after_two_passes_running() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let both = [(0, 0), (1, 0)];
    fx.served(&publisher, &both);
    let (mut preparer, commit) = failing(&fx, &publisher);
    let (filed, away) = (fx.filed((0, 0)), fx.t.path().join("away"));
    let mut pass = |events: usize| {
        let (told, request) = told(preparer.pass(&fx.eligible(&both), &mut fx.files()));
        assert_eq!(told.len(), events);
        whole(fx.publish(request));
        fx.labels()
    };
    fs::rename(&filed, &away).unwrap();
    assert_eq!(pass(0), both);
    // It can be read.
    fs::rename(&away, &filed).unwrap();
    assert_eq!(pass(0), both);
    fs::rename(&filed, &away).unwrap();
    assert_eq!(pass(0), both);
    // It is not known.
    *commit.lock().unwrap() = fx.commit((0, 0)).into();
    assert_eq!(pass(1), both);
    commit.lock().unwrap().clear();
    assert_eq!(pass(0), both);
    // A pass that does not come to the commit says nothing of it.
    let marker = fx.store.root().join(".lanternfish-store");
    fs::remove_file(&marker).unwrap();
    assert_eq!(pass(1), both);
    fs::write(&marker, b"").unwrap();
    assert_eq!(pass(0), [(1, 0)]);
}

/// What the row was made from is not what the store has, whatever becomes of the
/// new one: refused, or with other bytes than its manifest says.
#[test]
fn a_new_manifest_replaces_the_old_even_when_its_index_is_refused() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = [(0, 0), (0, 1), (1, 0)];
    fx.served(&publisher, &all);
    file_indexes(&fx.store, A, fx.commit((0, 0)), &[("x.scip", "", b"none")]);
    fx.file((0, 1), "another");
    let path = fx.filed((0, 1)).join("x.scip");
    let mut bytes = fs::read(&path).unwrap();
    bytes[0] ^= 1;
    fs::write(&path, bytes).unwrap();
    let (events, request) = told(
        fx.preparer(&publisher)
            .pass(&fx.eligible(&all), &mut fx.files()),
    );
    assert_eq!(events.len(), 2);
    whole(fx.publish(request));
    assert_eq!(fx.labels(), [(1, 0)]);
}

/// The store goes at the last of the commits, in each pass. What was read before
/// that withdraws, what is staged waits, and nothing is swept.
#[test]
fn an_early_ended_pass_applies_what_it_established() {
    let fx = Fx::new();
    let all = [(0, 0), (0, 1), (0, 2), (1, 0), (1, 1), (1, 2)];
    fx.served(&start(&fx.dir), &all);
    let staging = fx.dir.join(STAGING_DIR);
    fs::create_dir_all(&staging).unwrap();
    let left = staging.join(format!("{}.lfprep", "0".repeat(64)));
    fs::write(&left, b"of an ended process").unwrap();
    let publisher = start(&fx.dir);
    let mut preparer = fx.preparer(&publisher);
    let last = fx.commit((1, 2)).to_string();
    preparer
        .set_failing_for_test(move |commit| (commit == last).then_some(StoreError::Unavailable));
    // Nothing at all; no index; another index. Two are as they were.
    fs::remove_dir_all(fx.filed((0, 0))).unwrap();
    fs::remove_file(fx.filed((0, 1)).join("x.scip")).unwrap();
    file_indexes(&fx.store, A, fx.commit((0, 1)), &[]);
    fx.file((1, 0), "another");
    let mut pass = || {
        let (events, request) = told(preparer.pass(&fx.eligible(&all), &mut fx.files()));
        one(&events, LogKind::StoreUnavailable, "store_unavailable");
        whole(fx.publish(request));
        // The one that was prepared, for a pass that can ask for it.
        assert_eq!((staged(&fx), left.exists()), (2, true));
        fx.labels()
    };
    assert_eq!(pass(), [(0, 0), (0, 2), (1, 1), (1, 2)]);
    assert_eq!(pass(), [(0, 2), (1, 1), (1, 2)]);
}

/// By its serving row, also after a restart, and by what was staged when the
/// publish failed.
#[test]
fn an_unchanged_commit_is_not_read_again() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = [(0, 0), (0, 1), (1, 0)];
    fx.served(&publisher, &all[..2]);
    drop(publisher);
    let publisher = start(&fx.dir);
    let mut preparer = fx.preparer(&publisher);
    let before = indexes_read_for_test();
    let mut files = fx.files();
    whole(fx.publish(quiet(preparer.pass(&fx.eligible(&all), &mut files))));
    assert_eq!((indexes_read_for_test(), files.prepared.len()), (before, 0));
    assert_eq!(fx.labels(), all[..2]);

    fx.file((1, 0), "tool");
    fx.file((0, 0), "another");
    drop(quiet(preparer.pass(&fx.eligible(&all), &mut files)));
    assert_eq!(indexes_read_for_test(), before + 2);
    let pass = preparer.pass(&fx.eligible(&all), &mut files);
    assert_eq!(indexes_read_for_test(), before + 2);
    assert_eq!(files.prepared, [(0, 0), (1, 0)]);
    whole(fx.publish(quiet(pass)));
    assert_eq!(fx.labels(), all);
}

/// A commit that is no longer given has no row, and nothing is said of it.
#[test]
fn a_commit_that_is_not_eligible_has_no_row() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    fx.served(&publisher, &[(0, 0), (1, 0)]);
    let only = fx.eligible(&[(1, 0)]);
    let pass = fx.preparer(&publisher).pass(&only, &mut fx.files());
    whole(fx.publish(quiet(pass)));
    assert_eq!(fx.labels(), [(1, 0)]);
}

/// It is not looked at either: what the store has for it is something else by
/// now. The operator is told why, and once.
#[test]
fn a_commit_that_cannot_be_listed_keeps_its_row_and_stops_no_other() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    fx.served(&publisher, &[(0, 0), (0, 1)]);
    fx.file((1, 0), "tool");
    fs::remove_file(fx.filed((0, 0)).join("x.scip")).unwrap();
    file_indexes(&fx.store, A, fx.commit((0, 0)), &[]);
    let kept = |of: Eligible| Kept {
        of,
        why: "why".into(),
    };
    let first = kept(fx.eligible(&[(0, 0)]).remove(0));
    // One that never had a listing has no row, and gets none.
    let mut other = fx.eligible(&[(1, 1)]).remove(0);
    other.listing = [0; 32];
    fx.file((1, 1), "tool");
    let all = [first, kept(other)];
    let mut preparer = fx.preparer(&publisher);
    for others in [[(0, 1), (1, 0)], [(1, 0), (1, 2)]] {
        let pass = preparer.pass_keeping(&fx.eligible(&others), &all, &mut fx.files());
        let id = pass.id;
        let (events, request) = told(pass);
        let texts: Vec<_> = events.iter().map(LogRecord::text).collect();
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(texts.iter().all(|text| text.ends_with("why")), "{texts:?}");
        let published = fx.publish(request);
        preparer.after_publish(id, &published);
        whole(published);
        let is_served = others[0] == (0, 1);
        let rows = [(0, 0), (0, 1), (1, 0)];
        let rows = rows.into_iter().filter(|at| *at != (0, 1) || is_served);
        assert_eq!(fx.labels(), rows.collect::<Vec<_>>());
    }
    // A pass that does not name it any more looks at it again.
    let pass = preparer.pass(&fx.eligible(&[(0, 0), (1, 0)]), &mut fx.files());
    whole(fx.publish(quiet(pass)));
    assert_eq!(fx.labels(), [(1, 0)]);
}

const FLOOR: u64 = 1_000_000;

/// A preparer on a disk that has `space` bytes, of which only what is staged
/// takes any.
fn on_disk<'p>(fx: &Fx, publisher: &'p Publisher, space: &Arc<AtomicU64>) -> StorePreparer<'p> {
    let mut preparer = StorePreparer::new(fx.store.clone(), publisher, FLOOR);
    let space = space.clone();
    preparer.set_free_for_test(move |dir| {
        Some(
            space
                .load(Ordering::SeqCst)
                .saturating_sub(staged_bytes(dir)),
        )
    });
    preparer
}

#[test]
fn the_preparer_stops_above_the_disk_floor() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = [(0, 0), (0, 1), (0, 2), (1, 0)];
    fx.served(&publisher, &all[..1]);
    for at in &all[1..] {
        fx.file(*at, "tool");
    }
    // They differ in nothing that takes room.
    let serving = read_record(&fx.dir).unwrap().unwrap();
    let files = fs::read_dir(fx.dir.join(serving.base.dir)).unwrap();
    let mut files = files.map(|e| e.unwrap()).filter(|e| {
        let name = e.file_name().into_string().unwrap();
        name.ends_with(".lfprep")
    });
    let size = files.next().unwrap().metadata().unwrap().len();

    let space = Arc::new(AtomicU64::new(FLOOR + size - 1));
    let mut preparer = on_disk(&fx, &publisher, &space);
    let mut pass = |most: usize| {
        let mut files = fx.files();
        let before = indexes_read_for_test();
        let (events, request) = told(preparer.pass(&fx.eligible(&all), &mut files));
        assert!(indexes_read_for_test() - before <= most as u64);
        assert!(staged_bytes(&fx.dir) + FLOOR <= space.load(Ordering::SeqCst));
        let left = events
            .iter()
            .map(|e| e.text().matches("disk_floor").count());
        (left.sum::<usize>(), files.prepared, request)
    };
    // A byte too few for one. What is served stays.
    let (left, _, request) = pass(1);
    assert_eq!((left, staged(&fx)), (3, 0));
    whole(fx.publish(request));
    assert_eq!(fx.labels(), all[..1]);
    // Room for one, and the next pass goes on with the others.
    space.store(FLOOR + size, Ordering::SeqCst);
    let (left, _, request) = pass(1);
    assert_eq!((left, staged(&fx)), (2, 1));
    let had = fx.labels().len();
    whole(fx.publish(request));
    assert_eq!(fx.labels().len(), had + 1);
    space.store(FLOOR + 9 * size, Ordering::SeqCst);
    let (left, prepared, request) = pass(2);
    assert_eq!((left, prepared.len()), (0, 2));
    whole(fx.publish(request));
    assert_eq!(fx.labels(), all);
}

/// Each is prepared once and not again until there is room. And free space that
/// is not known is none.
#[test]
fn a_file_that_does_not_fit_does_not_keep_the_others_out() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = [(0, 0), (1, 0)];
    fx.file((0, 0), "tool");
    fx.file((1, 0), "tool");
    let fits = Arc::new(Mutex::new(Some(FLOOR + 1)));
    let mut preparer = StorePreparer::new(fx.store.clone(), &publisher, FLOOR);
    let free = fits.clone();
    preparer.set_free_for_test(move |_| *free.lock().unwrap());
    for prepared in [&all[..1], &all[1..], &[]] {
        let mut files = fx.files();
        let (events, _) = told(preparer.pass(&fx.eligible(&all), &mut files));
        one(&events, LogKind::NotPrepared, "disk_floor");
        assert_eq!(events[0].text().lines().count(), 2);
        assert_eq!(files.prepared, prepared);
    }
    *fits.lock().unwrap() = None;
    let mut files = fx.files();
    let (events, _) = told(preparer.pass(&fx.eligible(&all), &mut files));
    one(&events, LogKind::NotPrepared, "disk_floor");
    assert_eq!((files.prepared.len(), staged(&fx)), (0, 0));
    *fits.lock().unwrap() = Some(2 * FLOOR);
    drop(quiet(preparer.pass(&fx.eligible(&all), &mut fx.files())));
    assert_eq!(staged(&fx), 2);
}

/// Two that do not fit are before it.
#[test]
fn a_smaller_file_is_staged_in_the_pass_that_large_ones_do_not_fit_in() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = [(0, 0), (0, 1), (0, 2)];
    let of_one = [doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)])];
    let small = |at: At| {
        let bytes = index_by("tool", &of_one);
        file_indexes(&fx.store, A, fx.commit(at), &[("x.scip", "", &bytes)]);
    };
    small((0, 2));
    // Of how many bytes its file is.
    let mut other = fx.preparer(&publisher);
    drop(quiet(other.pass(&fx.eligible(&all[2..]), &mut fx.files())));
    let size = staged_bytes(&fx.dir);
    fs::remove_dir_all(fx.dir.join(STAGING_DIR)).unwrap();
    fx.file((0, 0), "tool");
    fx.file((0, 1), "tool");
    let space = Arc::new(AtomicU64::new(FLOOR + size));
    let mut preparer = on_disk(&fx, &publisher, &space);
    let mut files = fx.files();
    let (events, request) = told(preparer.pass(&fx.eligible(&all), &mut files));
    one(&events, LogKind::NotPrepared, "disk_floor");
    let left = events[0].text();
    assert_eq!(left.lines().count(), 2);
    assert!(all[..2].iter().all(|at| left.contains(fx.commit(*at))));
    assert_eq!(files.prepared, [(0, 0), (0, 2)]);
    assert_eq!((staged(&fx), staged_bytes(&fx.dir)), (1, size));
    whole(fx.publish(request));
    assert_eq!(staged(&fx), 0);
}

/// The old file is of something that the store no longer has.
#[test]
fn a_changed_commit_below_the_disk_floor_loses_its_row() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let both = [(0, 0), (1, 0)];
    fx.served(&publisher, &both);
    fx.file((0, 0), "another");
    let mut preparer = on_disk(&fx, &publisher, &Arc::new(AtomicU64::new(FLOOR)));
    let (events, request) = told(preparer.pass(&fx.eligible(&both), &mut fx.files()));
    one(&events, LogKind::NotPrepared, "disk_floor");
    whole(fx.publish(request));
    assert_eq!(fx.labels(), [(1, 0)]);
}

#[test]
fn a_refused_index_costs_its_own_commit_only() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = [(0, 0), (0, 1), (1, 0)];
    fx.file((1, 0), "tool");
    // No index; and one whose bytes are not those of its manifest.
    file_indexes(&fx.store, A, fx.commit((0, 0)), &[("x.scip", "", b"none")]);
    fx.file((0, 1), "tool");
    let path = fx.filed((0, 1)).join("x.scip");
    let mut bytes = fs::read(&path).unwrap();
    bytes[0] ^= 1;
    fs::write(&path, bytes).unwrap();
    let mut preparer = fx.preparer(&publisher);
    let (events, request) = told(preparer.pass(&fx.eligible(&all), &mut fx.files()));
    let texts = texts(&events);
    assert_eq!(texts.len(), 2);
    for (what, why) in [((0, 0), "NotAnIndex"), ((0, 1), "NotWhole")] {
        let is_it = |t: &&(LogKind, &str)| t.1.contains(fx.commit(what)) && t.1.contains(why);
        assert_eq!(texts.iter().filter(is_it).count(), 1, "{texts:?}");
    }
    whole(fx.publish(request));
    assert_eq!(fx.labels(), [(1, 0)]);

    let mut small = Limits::default();
    small.reader.index_bytes = 8;
    let mut preparer = fx.preparer(&publisher);
    preparer.set_limits_for_test(small);
    fx.file((1, 0), "another");
    let (events, _) = told(preparer.pass(&fx.eligible(&all[2..]), &mut fx.files()));
    one(&events, LogKind::NotPrepared, "TooLarge");
}

/// It is told each time, and is read again when the manifest is another.
#[test]
fn a_refused_index_is_not_read_again() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let of = fx.eligible(&[(0, 0)]);
    let mut preparer = fx.preparer(&publisher);
    let mut reads = || {
        let before = indexes_read_for_test();
        let (events, _) = told(preparer.pass(&of, &mut fx.files()));
        one(&events, LogKind::NotPrepared, "NotAnIndex");
        indexes_read_for_test() - before
    };
    let file = |bytes| file_indexes(&fx.store, A, fx.commit((0, 0)), &[("x.scip", "", bytes)]);
    file(b"none");
    assert_eq!([reads(), reads(), reads()], [1, 0, 0]);
    file(b"none either");
    assert_eq!([reads(), reads()], [1, 0]);
    fx.file((0, 0), "tool");
    drop(quiet(preparer.pass(&of, &mut fx.files())));
    assert_eq!(staged(&fx), 1);
}

/// Its repositories' directories are gone, as in a bucket that was emptied.
#[test]
fn an_empty_store_root_retracts_nothing() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let both = [(0, 0), (1, 0)];
    let mut preparer = fx.preparer(&publisher);
    // Nothing was ever there: in order.
    whole(fx.publish(quiet(preparer.pass(&fx.eligible(&both), &mut fx.files()))));
    fx.served(&publisher, &both);
    for at in both {
        fs::remove_dir_all(fx.filed(at).parent().unwrap()).unwrap();
    }
    let (events, request) = told(preparer.pass(&fx.eligible(&both), &mut fx.files()));
    one(&events, LogKind::StoreUnavailable, "no repositories");
    whole(fx.publish(request));
    assert_eq!(fx.labels(), both);
}

/// Without its directory and without its marker; also when it goes while a
/// commit is prepared, which is staged for a later pass then.
#[test]
fn an_unavailable_store_keeps_what_is_served() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = [(0, 0), (0, 1), (1, 0)];
    fx.served(&publisher, &all[..2]);
    let root = fx.store.root().to_path_buf();
    let (marker, away) = (root.join(".lanternfish-store"), fx.t.path().join("away"));
    let mut preparer = fx.preparer(&publisher);
    let keeps = |preparer: &mut StorePreparer, files: &mut Files| {
        let (events, request) = told(preparer.pass(&fx.eligible(&all), files));
        one(&events, LogKind::StoreUnavailable, "store_unavailable");
        whole(fx.publish(request));
        assert_eq!(fx.labels(), all[..2]);
    };
    for from in [&root, &marker] {
        fs::rename(from, &away).unwrap();
        keeps(&mut preparer, &mut fx.files());
        fs::rename(&away, from).unwrap();
    }
    fx.file((1, 0), "tool");
    let mut files = fx.files();
    files.during = Some(Box::new(|| fs::rename(&marker, &away).unwrap()));
    keeps(&mut preparer, &mut files);
    assert_eq!(staged(&fx), 1);
    fs::rename(&away, &marker).unwrap();
    let before = indexes_read_for_test();
    whole(fx.publish(quiet(preparer.pass(&fx.eligible(&all), &mut fx.files()))));
    assert_eq!(indexes_read_for_test(), before);
    assert_eq!(fx.labels(), all);
}

/// The read hangs until the test lets it go; the clock passes the deadline
/// then.
#[test]
fn a_hung_store_ends_the_pass_and_keeps_what_is_served() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = [(0, 0), (1, 0)];
    fx.served(&publisher, &all[..1]);
    fx.file((1, 0), "tool");
    let (go, wait) = mpsc::channel::<()>();
    let (hangs, wait) = (Arc::new(AtomicBool::new(true)), Mutex::new(wait));
    let late = Arc::new(AtomicU64::new(0));
    let mut preparer = fx.preparer(&publisher);
    let (clock, seconds) = (late.clone(), late.clone());
    let is_hung = hangs.clone();
    let start = Instant::now();
    preparer.set_reading_for_test(
        move || start + Duration::from_secs(clock.load(Ordering::SeqCst)),
        move || {
            if is_hung.swap(false, Ordering::SeqCst) {
                seconds.fetch_add(3600, Ordering::SeqCst);
                wait.lock().unwrap().recv().unwrap();
            }
        },
    );
    // The second finds the read of the first still there.
    for _ in 0..2 {
        let (events, request) = told(preparer.pass(&fx.eligible(&all), &mut fx.files()));
        one(&events, LogKind::StoreUnavailable, "took too long");
        whole(fx.publish(request));
        assert_eq!(fx.labels(), all[..1]);
    }
    go.send(()).unwrap();
    let until = Instant::now() + Duration::from_secs(30);
    let request = loop {
        let (events, request) = told(preparer.pass(&fx.eligible(&all), &mut fx.files()));
        if events.is_empty() {
            break request;
        }
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    };
    whole(fx.publish(request));
    assert_eq!(fx.labels(), all);
}

/// A preparer whose clock passes every deadline in the next read, each time that
/// the flag is set. That read comes back when `hung` can be locked.
fn late<'p>(
    fx: &Fx,
    publisher: &'p Publisher,
    hung: &Arc<Mutex<()>>,
) -> (StorePreparer<'p>, Arc<AtomicBool>) {
    let mut preparer = fx.preparer(publisher);
    let is_late = Arc::new(AtomicBool::new(false));
    let (flag, hung) = (is_late.clone(), hung.clone());
    let clock = Arc::new(AtomicU64::new(0));
    let (seconds, start) = (clock.clone(), Instant::now());
    preparer.set_reading_for_test(
        move || start + Duration::from_secs(clock.load(Ordering::SeqCst)),
        move || {
            if flag.swap(false, Ordering::SeqCst) {
                seconds.fetch_add(3600, Ordering::SeqCst);
                drop(hung.lock().unwrap());
            }
        },
    );
    (preparer, is_late)
}

/// What is staged is published and what was withdrawn goes, though the read of
/// the one index never comes back.
#[test]
fn one_late_index_does_not_stop_the_others() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = [(0, 0), (0, 1), (0, 2), (1, 0)];
    fx.served(&publisher, &all[1..2]);
    fs::remove_file(fx.filed((0, 1)).join("x.scip")).unwrap();
    file_indexes(&fx.store, A, fx.commit((0, 1)), &[]);
    for at in [(0, 0), (0, 2), (1, 0)] {
        fx.file(at, "tool");
    }
    let hung = Arc::new(Mutex::new(()));
    let hangs = hung.lock().unwrap();
    let (mut preparer, is_late) = late(&fx, &publisher, &hung);
    for n in 0..3 {
        let mut files = fx.files();
        files.before_index = Some(Box::new(|at| {
            is_late.store(at == (0, 0), Ordering::SeqCst);
        }));
        let (events, request) = told(preparer.pass(&fx.eligible(&all), &mut files));
        one(&events, LogKind::NotPrepared, "set aside, passes: 1");
        assert!(events[0].text().contains(fx.commit((0, 0))));
        // It is not tried again beside the read that hangs.
        assert_eq!(files.prepared.contains(&(0, 0)), n == 0);
        whole(fx.publish(request));
        assert_eq!(fx.labels(), [(0, 2), (1, 0)]);
    }
    drop(hangs);
    let until = Instant::now() + Duration::from_secs(30);
    let request = loop {
        let (events, request) = told(preparer.pass(&fx.eligible(&all), &mut fx.files()));
        if events.is_empty() {
            break request;
        }
        assert!(Instant::now() < until);
        std::thread::sleep(Duration::from_millis(5));
    };
    whole(fx.publish(request));
    assert_eq!(fx.labels(), [(0, 0), (0, 2), (1, 0)]);
}

/// Up to a limit, and from the beginning when the manifest is another.
#[test]
fn a_late_commit_is_set_aside_for_twice_as_many_passes_each_time() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    fx.file((0, 0), "tool");
    let (mut preparer, is_late) = late(&fx, &publisher, &Arc::default());
    let mut pass = || {
        let mut files = fx.files();
        files.before_index = Some(Box::new(|_| is_late.store(true, Ordering::SeqCst)));
        let (events, _) = told(preparer.pass(&fx.eligible(&[(0, 0)]), &mut files));
        let text = events[0].text();
        let passes: usize = text.rsplit(' ').next().unwrap().parse().unwrap();
        (files.prepared.len(), passes)
    };
    assert_eq!(pass(), (1, 1));
    for (before, passes) in [
        (1, 2),
        (2, 4),
        (4, 8),
        (8, 16),
        (16, 32),
        (32, 64),
        (64, 64),
    ] {
        for _ in 0..before {
            assert_eq!(pass(), (0, before));
        }
        // Its thread may still be about to end.
        let tried = (0..1000).find_map(|_| {
            std::thread::sleep(Duration::from_millis(1));
            Some(pass()).filter(|(tried, _)| *tried == 1)
        });
        assert_eq!(tried, Some((1, passes)));
    }
    fx.file((0, 0), "another");
    assert_eq!(pass(), (1, 1));
    // By the order of `CommitState::ALL`: the fourth is `SetAside`.
    assert_eq!(preparer.states(), [0, 0, 0, 1, 0]);
}

/// Of a commit whose manifest is not read in time, what is served stays, and
/// the others are looked at.
#[test]
fn one_late_manifest_does_not_stop_the_others() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let both = [(0, 0), (1, 0)];
    fx.served(&publisher, &both[..1]);
    fx.file((1, 0), "tool");
    let hung = Arc::new(Mutex::new(()));
    let hangs = hung.lock().unwrap();
    let mut preparer = fx.preparer(&publisher);
    let (reads, clock) = (AtomicU64::new(0), Arc::new(AtomicU64::new(0)));
    let (seconds, start, is_hung) = (clock.clone(), Instant::now(), hung.clone());
    preparer.set_reading_for_test(
        move || start + Duration::from_secs(clock.load(Ordering::SeqCst)),
        // The first is of the store itself.
        move || {
            if reads.fetch_add(1, Ordering::SeqCst) == 1 {
                seconds.fetch_add(3600, Ordering::SeqCst);
                drop(is_hung.lock().unwrap());
            }
        },
    );
    for _ in 0..3 {
        let (events, request) = told(preparer.pass(&fx.eligible(&both), &mut fx.files()));
        one(&events, LogKind::NotPrepared, "set aside");
        whole(fx.publish(request));
        assert_eq!(fx.labels(), both);
    }
    drop(hangs);
}

/// Files that an ended process staged for commits that are not served now.
fn leave_two(fx: &Fx) {
    fx.file((0, 2), "tool");
    fx.file((1, 2), "tool");
    let publisher = start(&fx.dir);
    let of = fx.eligible(&[(0, 2), (1, 2)]);
    drop(quiet(fx.preparer(&publisher).pass(&of, &mut fx.files())));
    assert_eq!(staged(fx), 2);
}

#[test]
fn leftovers_are_swept_until_a_publish_has_done_it() {
    let fx = Fx::new();
    leave_two(&fx);
    let publisher = start(&fx.dir);
    let of = fx.eligible(&[(0, 0)]);
    let mut preparer = fx.preparer(&publisher);
    // Its request was for the sweep, and is not published.
    drop(quiet(preparer.pass(&of, &mut fx.files())));
    assert_eq!(staged(&fx), 2);
    whole(fx.publish(quiet(preparer.pass(&of, &mut fx.files()))));
    assert_eq!(staged(&fx), 0);
}

/// One was staged and is of another index by now. The request that gives it up
/// is not published, and what an older one came to says nothing of it. Nor does
/// a publish that found the staging directory in use.
#[test]
fn an_unwanted_file_is_given_up_until_it_is_gone() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let of = fx.eligible(&[(0, 0), (1, 0)]);
    let mut preparer = fx.preparer(&publisher);
    fx.file((1, 0), "tool");
    let pass = preparer.pass(&of, &mut fx.files());
    let (oldest, first) = (pass.id, quiet(pass));
    // Of other content, so that its file has another name.
    let other = index_by("tool", &[doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)])]);
    file_indexes(&fx.store, A, fx.commit((0, 0)), &[("x.scip", "", &other)]);
    drop(quiet(preparer.pass(&of, &mut fx.files())));
    fx.file((0, 0), "tool");
    // The store goes while that is prepared.
    let marker = fx.store.root().join(".lanternfish-store");
    let mut files = fx.files();
    files.during = Some(Box::new(|| fs::remove_file(&marker).unwrap()));
    let (events, request) = told(preparer.pass(&of, &mut files));
    one(&events, LogKind::StoreUnavailable, "store_unavailable");
    drop(request);
    fs::write(&marker, b"").unwrap();
    assert_eq!(staged(&fx), 3);
    let published = fx.publish(first);
    preparer.after_publish(oldest, &published);
    whole(published);
    assert_eq!(staged(&fx), 2);

    let pass = preparer.pass(&of, &mut fx.files());
    let (id, request) = (pass.id, quiet(pass));
    let staging = fs::File::open(fx.dir.join(STAGING_DIR)).unwrap();
    staging.try_lock().unwrap();
    let published = fx.publish(request);
    preparer.after_publish(id, &published);
    staging.unlock().unwrap();
    whole(published);
    assert_eq!((staged(&fx), fx.labels()), (2, vec![(0, 0), (1, 0)]));
    whole(fx.publish(quiet(preparer.pass(&of, &mut fx.files()))));
    assert_eq!(staged(&fx), 0);
}

#[test]
fn a_pass_that_was_stopped_sweeps_nothing() {
    let fx = Fx::new();
    leave_two(&fx);
    fx.file((0, 0), "tool");
    let publisher = start(&fx.dir);
    let of = fx.eligible(&[(0, 0)]);
    let space = Arc::new(AtomicU64::new(FLOOR));
    let mut preparer = on_disk(&fx, &publisher, &space);
    // The store goes after the commit was found not to fit: short of room, and
    // ended early too.
    let (looks, commit) = (AtomicU64::new(0), fx.commit((0, 0)).to_string());
    preparer.set_failing_for_test(move |of| {
        let is_second = of == commit && looks.fetch_add(1, Ordering::SeqCst) == 1;
        is_second.then_some(StoreError::Unavailable)
    });
    let (events, request) = told(preparer.pass(&of, &mut fx.files()));
    let texts = texts(&events);
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(texts[0].1.contains("disk_floor"), "{texts:?}");
    assert!(texts[1].1.contains("store_unavailable"), "{texts:?}");
    whole(fx.publish(request));
    assert_eq!(staged(&fx), 2);
    let marker = fx.store.root().join(".lanternfish-store");
    fs::remove_file(&marker).unwrap();
    let (events, request) = told(preparer.pass(&of, &mut fx.files()));
    one(&events, LogKind::StoreUnavailable, "store_unavailable");
    whole(fx.publish(request));
    assert_eq!(staged(&fx), 2);
    // The first that is neither.
    fs::write(&marker, b"").unwrap();
    space.store(2 * FLOOR, Ordering::SeqCst);
    whole(fx.publish(quiet(preparer.pass(&of, &mut fx.files()))));
    assert_eq!(staged(&fx), 0);
    assert_eq!(fx.labels(), [(0, 0)]);
}

/// The leftovers are what fills the disk: without a sweep it would stay so.
#[test]
fn a_pass_short_of_room_only_still_sweeps() {
    let fx = Fx::new();
    leave_two(&fx);
    let publisher = start(&fx.dir);
    let both = [(0, 0), (1, 0)];
    fx.file((0, 0), "tool");
    fx.file((1, 0), "tool");
    let space = Arc::new(AtomicU64::new(FLOOR + staged_bytes(&fx.dir)));
    let mut preparer = on_disk(&fx, &publisher, &space);
    let pass = preparer.pass(&fx.eligible(&both), &mut fx.files());
    let id = pass.id;
    let (events, request) = told(pass);
    one(&events, LogKind::NotPrepared, "disk_floor");
    let published = fx.publish(request);
    preparer.after_publish(id, &published);
    whole(published);
    assert_eq!((staged(&fx), fx.labels()), (0, vec![]));
    whole(fx.publish(quiet(preparer.pass(&fx.eligible(&both), &mut fx.files()))));
    assert_eq!(fx.labels(), both);
}

/// An index of other bytes that says the same makes the same file, which the
/// base has. So does one that was withdrawn and has come back.
#[test]
fn a_file_that_the_base_has_does_not_stay_staged() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let both = [(0, 0), (1, 0)];
    fx.served(&publisher, &both);
    let mut preparer = fx.preparer(&publisher);
    let mut pass = || {
        let pass = preparer.pass(&fx.eligible(&both), &mut fx.files());
        let id = pass.id;
        let published = fx.publish(quiet(pass));
        preparer.after_publish(id, &published);
        whole(published);
        (staged(&fx), fx.labels())
    };
    fx.file((0, 0), "another");
    assert_eq!(pass(), (0, both.to_vec()));
    fs::remove_file(fx.filed((0, 0)).join("x.scip")).unwrap();
    file_indexes(&fx.store, A, fx.commit((0, 0)), &[]);
    assert_eq!(pass(), (0, vec![(1, 0)]));
    fx.file((0, 0), "tool");
    assert_eq!(pass(), (0, both.to_vec()));
}

/// The older one has a row that was withdrawn since and lacks one that is new.
/// What became of it says nothing of its own commits.
#[test]
fn an_older_request_is_refused_after_a_newer_one() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = [(0, 0), (0, 1), (1, 0)];
    fx.served(&publisher, &[(0, 0), (1, 0)]);
    let mut preparer = fx.preparer(&publisher);
    let mut pass = || {
        let pass = preparer.pass(&fx.eligible(&all), &mut fx.files());
        (pass.id, quiet(pass))
    };
    let (_, oldest) = pass();
    let (old, older) = pass();
    fs::remove_file(fx.filed((0, 0)).join("x.scip")).unwrap();
    file_indexes(&fx.store, A, fx.commit((0, 0)), &[]);
    fx.file((0, 1), "tool");
    let (new, newer) = pass();
    // That a newer one was made does not matter, only that it was published.
    whole(fx.publish(oldest));
    assert_eq!(fx.labels(), [(0, 0), (1, 0)]);
    let published = fx.publish(newer);
    preparer.after_publish(new, &published);
    whole(published);
    assert_eq!(fx.labels(), all[1..]);

    let published = fx.publish(older);
    assert_eq!(fx.labels(), all[1..]);
    preparer.after_publish(old, &published);
    assert!(published.repair.is_none());
    let events: Vec<_> = published.events.into_iter().map(|e| e.for_log()).collect();
    one(&events, LogKind::LeftOut, "older");
    let before = indexes_read_for_test();
    whole(fx.publish(quiet(preparer.pass(&fx.eligible(&all), &mut fx.files()))));
    assert_eq!((indexes_read_for_test(), staged(&fx)), (before, 0));
    assert_eq!(fx.labels(), all[1..]);
}

#[test]
fn what_a_publish_lost_is_prepared_again_first() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = [(0, 0), (0, 1), (1, 0), (1, 1)];
    fx.file((0, 0), "tool");
    let mut preparer = fx.preparer(&publisher);
    let first = quiet(preparer.pass(&fx.eligible(&all), &mut fx.files()));
    let known = fs::read_dir(fx.dir.join(STAGING_DIR)).unwrap();
    let known: Vec<_> = known.map(|e| e.unwrap().file_name()).collect();
    drop(first);
    fx.file((1, 1), "tool");
    let pass = preparer.pass(&fx.eligible(&all), &mut fx.files());
    let (id, request) = (pass.id, quiet(pass));
    // The file of the last commit is gone before it is published.
    for e in fs::read_dir(fx.dir.join(STAGING_DIR)).unwrap() {
        let e = e.unwrap();
        if !known.contains(&e.file_name()) {
            fs::remove_file(e.path()).unwrap();
        }
    }
    let published = fx.publish(request);
    assert!(published.repair.is_some());
    assert_eq!(fx.labels(), [(0, 0)]);
    preparer.after_publish(id, &published);
    fx.file((0, 1), "tool");
    fx.file((1, 0), "tool");
    let mut files = fx.files();
    let pass = preparer.pass(&fx.eligible(&all), &mut files);
    assert_eq!(files.prepared, [(1, 1), (0, 1), (1, 0)]);
    whole(fx.publish(quiet(pass)));
    assert_eq!(fx.labels(), all);
}

/// The second pass is over before the first request is published.
#[test]
fn a_result_of_an_older_request_is_matched_to_its_own_commits() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = fx.eligible(&[(0, 0), (0, 1), (1, 0)]);
    let mut preparer = fx.preparer(&publisher);
    fx.file((1, 0), "tool");
    let pass = preparer.pass(&all, &mut fx.files());
    let (id, first) = (pass.id, quiet(pass));
    fs::remove_dir_all(fx.dir.join(STAGING_DIR)).unwrap();
    fx.file((0, 0), "tool");
    fx.file((0, 1), "tool");
    drop(quiet(preparer.pass(&all, &mut fx.files())));
    let published = fx.publish(first);
    assert_eq!(published.repair.as_ref().unwrap().stage_again(), [0]);
    preparer.after_publish(id, &published);
    let mut files = fx.files();
    let pass = preparer.pass(&all, &mut files);
    assert_eq!(files.prepared, [(1, 0)]);
    whole(fx.publish(quiet(pass)));
    assert_eq!(fx.labels(), [(0, 0), (0, 1), (1, 0)]);
}

/// Every row is lost, and no file: nothing is prepared again.
#[test]
fn what_lost_its_table_only_is_asked_for_again() {
    let fx = Fx::new();
    let (publisher, event) = Publisher::start_linking_with_for_test(&fx.dir, link);
    assert!(event.is_none());
    let both = [(0, 0), (1, 0)];
    fx.served(&publisher, &both[..1]);
    fx.file((1, 0), "tool");
    let mut preparer = fx.preparer(&publisher);
    let pass = preparer.pass(&fx.eligible(&both), &mut fx.files());
    let (id, request) = (pass.id, quiet(pass));
    NO_LINKS.set(true);
    let published = fx.publish(request);
    NO_LINKS.set(false);
    assert!(published.repair.is_some());
    assert_eq!(fx.labels(), []);
    preparer.after_publish(id, &published);
    let before = indexes_read_for_test();
    whole(fx.publish(quiet(preparer.pass(&fx.eligible(&both), &mut fx.files()))));
    assert_eq!(indexes_read_for_test(), before);
    assert_eq!(fx.labels(), both);
}

/// Neither its bytes nor the record of the generation, whatever the store has.
/// A link to itself is an error for whoever runs the test.
#[test]
fn an_unreadable_serving_table_gives_no_request() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let both = [(0, 0), (1, 0)];
    fx.served(&publisher, &both);
    let mut preparer = fx.preparer(&publisher);
    let marker = fx.store.root().join(".lanternfish-store");
    let away = fx.t.path().join("away");
    let segment = fx.dir.join(read_record(&fx.dir).unwrap().unwrap().base.dir);
    let table = segment.join(table::TABLE_FILE);
    for file in [&table, &fx.dir.join("CURRENT")] {
        fs::rename(file, &away).unwrap();
        std::os::unix::fs::symlink(file, file).unwrap();
        for has_store in [true, false] {
            if !has_store {
                fs::remove_file(&marker).unwrap();
            }
            let pass = preparer.pass(&fx.eligible(&both), &mut fx.files());
            assert!(pass.request.is_none());
            let events: Vec<_> = pass.events.into_iter().map(|e| e.for_log()).collect();
            one(&events, LogKind::TableUnreadable, "table_unreadable");
        }
        fs::write(&marker, b"").unwrap();
        fs::remove_file(file).unwrap();
        fs::rename(&away, file).unwrap();
    }
    whole(fx.publish(quiet(preparer.pass(&fx.eligible(&both), &mut fx.files()))));
    assert_eq!(fx.labels(), both);
}

/// It was read and is no table: nothing is served, and all is made anew.
#[test]
fn a_bad_serving_table_does_not_stop_the_passes() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let both = [(0, 0), (1, 0)];
    fx.served(&publisher, &both);
    let segment = fx.dir.join(read_record(&fx.dir).unwrap().unwrap().base.dir);
    fs::write(segment.join(table::TABLE_FILE), b"no table").unwrap();
    assert_eq!(fx.labels(), []);
    let mut preparer = fx.preparer(&publisher);
    let (events, request) = told(preparer.pass(&fx.eligible(&both), &mut fx.files()));
    one(&events, LogKind::Table, "");
    whole(fx.publish(request));
    assert_eq!(fx.labels(), both);
}

#[test]
fn the_debug_text_of_a_pass_does_not_depend_on_its_commits() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    fx.file((0, 0), "tool");
    let mut preparer = fx.preparer(&publisher);
    let text = |preparer: &StorePreparer, pass: &Pass| format!("{preparer:?} {pass:?}");
    let none = preparer.pass(&[], &mut fx.files());
    let none = text(&preparer, &none);
    let eligible = fx.eligible(&[(0, 0)]);
    let one = preparer.pass(&eligible, &mut fx.files());
    assert_eq!(text(&preparer, &one), none);
    assert_eq!(none, "StorePreparer { .. } Pass { .. }");
    assert_eq!(format!("{:?}", eligible[0]), "Eligible { .. }");
}

/// While a read hangs and no time passes. The read never comes back, and
/// nothing is read after it; what was staged stays for the next start.
#[test]
fn a_pass_that_is_to_stop_ends_while_a_read_hangs() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let all = [(0, 0), (1, 0)];
    for at in all {
        fx.file(at, "tool");
    }
    let stop = Arc::new(AtomicBool::new(false));
    let hung = Arc::new(Mutex::new(()));
    let held = hung.lock().unwrap();
    let reads = Arc::new(AtomicU64::new(0));
    let mut preparer = fx.preparer(&publisher);
    preparer.stop_when(stop.clone());
    let (now, count, stops, hangs) = (Instant::now(), reads.clone(), stop, hung.clone());
    preparer.set_reading_for_test(
        move || now,
        move || {
            // The store, a manifest and its index; then the next manifest.
            if count.fetch_add(1, Ordering::SeqCst) == 3 {
                stops.store(true, Ordering::SeqCst);
                drop(hangs.lock().unwrap());
            }
        },
    );
    drop(preparer.pass(&fx.eligible(&all), &mut fx.files()));
    assert_eq!(reads.load(Ordering::SeqCst), 4);
    drop(preparer.pass(&fx.eligible(&all), &mut fx.files()));
    assert_eq!((reads.load(Ordering::SeqCst), staged(&fx)), (4, 1));
    drop(held);
}
