//! Publishing: prepared files are staged, linked into the segment of the
//! generation that serves their commits, and named in its table.

mod common;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::rc::Rc;
use std::sync::Arc;

use common::{ref_at, repo_entry, tree_commit, wait_for_writer_lock};
use lanternfish_core::{IndexStats, Manifest, SkipRules};
use lanternfish_index::SpikeEngine;
use lanternfish_index::limits::BuildOpts;
use lanternfish_index::nav::{self, NavBuild};
use lanternfish_index::scip::prepared::{bytes_written_for_test, file_name, files_read_for_test};
use lanternfish_index::scip::preparer::Eligible;
use lanternfish_index::scip::publish::{
    Expected, Published, Publisher, Request, STAGING_DIR, StageError, Staged, Wants,
    at_begin_for_test, pauses_for_test,
};
use lanternfish_index::scip::table::{
    self, LogKind, LogRecord, Opened, Produced, Recorded, TABLE_FILE, Table,
};
use lanternfish_index::scip::{Label, Outcome, Prepared, View};
use lanternfish_index::snapshot::{CURRENT_FILE, SEGMENTS_DIR, read_record};
use lanternfish_index::update::{
    TEST_COUNT_FAULTS_ENV, TEST_CRASH_AT_ENV, compact_with_scip, update_with_scip,
};

#[path = "common/scip_index.rs"]
mod scip_index;
use scip_index::{DEF, SYM, Tree, UTF8, doc, file_indexes, index, occ, place, store};

const REPO: &str = "synth/scip";

// ----------------------------------------------------------------- helpers

/// A repository with three commits, each on a branch of its own, and an index
/// directory.
struct Fx {
    /// None in the child of a kill test, which does not own it.
    _t: Option<tempfile::TempDir>,
    root: PathBuf,
    dir: PathBuf,
    nav: Option<NavBuild>,
    /// (commit, root tree)
    commits: Vec<(String, String)>,
}

impl Fx {
    fn new() -> Fx {
        let t = tempfile::tempdir().unwrap();
        let mirror = t.path().join("g.git");
        let commits = ["one", "two", "three"].map(|name| {
            let files: [(&str, &[u8]); 3] = [
                ("a.go", b"func Open() {}\n"),
                ("use.go", b"x.Open()\n"),
                (name, name.as_bytes()),
            ];
            tree_commit(&mirror, &format!("refs/heads/{name}"), &files)
        });
        Fx::at(t.path().to_path_buf(), commits.to_vec(), Some(t))
    }

    fn at(root: PathBuf, commits: Vec<(String, String)>, t: Option<tempfile::TempDir>) -> Fx {
        Fx {
            _t: t,
            dir: root.join("ix"),
            root,
            nav: None,
            commits,
        }
    }

    /// The first `n` commits, the first on the default branch.
    fn manifest(&self, n: usize) -> Manifest {
        let names = ["refs/heads/main", "refs/heads/two", "refs/heads/three"];
        let refs = names.iter().zip(&self.commits).take(n);
        let refs = refs.map(|(name, c)| ref_at(name, c)).collect();
        let mut m = Manifest {
            format_version: 1,
            tier: "scip".into(),
            repos: vec![repo_entry(REPO, &self.root.join("g.git"), refs)],
        };
        m.sort();
        m
    }

    fn prepared(&self, n: usize) -> Prepared {
        prepared(&self.commits[n].0)
    }

    fn stage(&self, publisher: &Publisher, n: usize) -> Had {
        Had::of(&self.stage_once(publisher, n), n)
    }

    fn stage_once(&self, publisher: &Publisher, n: usize) -> Staged {
        publisher.stage(&self.prepared(n), stored(n)).unwrap()
    }

    fn staged(&self, publisher: &Publisher, of: &[usize]) -> Vec<Had> {
        of.iter().map(|n| self.stage(publisher, *n)).collect()
    }

    fn engine(&self) -> SpikeEngine {
        match &self.nav {
            Some(nav) => SpikeEngine::legacy_d2().with_nav(nav.clone()),
            None => SpikeEngine::legacy_d2(),
        }
    }

    fn index_with(&self, n: usize, scip: Option<Request>) -> (IndexStats, Published) {
        let made = self
            .engine()
            .index_with_scip(&self.manifest(n), &self.dir, scip);
        made.unwrap()
    }

    fn update_with(&self, n: usize, scip: Option<Request>) -> (IndexStats, Published) {
        let (m, opts) = (self.manifest(n), BuildOpts::default());
        let rules = &SkipRules::LEGACY_D2;
        let made = update_with_scip(&self.dir, &m, rules, &opts, self.nav.as_ref(), scip);
        made.unwrap().unwrap()
    }

    fn compact_with(&self, n: usize, scip: Option<Request>) -> (IndexStats, Published) {
        let (m, opts) = (self.manifest(n), BuildOpts::default());
        let rules = &SkipRules::LEGACY_D2;
        compact_with_scip(&self.dir, &m, rules, &opts, self.nav.as_ref(), scip).unwrap()
    }

    fn index(&self, n: usize, publisher: &Publisher, staged: &[Had]) -> Published {
        self.index_with(n, Some(ask(publisher, staged))).1
    }

    fn update(&self, n: usize, publisher: &Publisher, staged: &[Had]) -> Published {
        self.update_with(n, Some(ask(publisher, staged))).1
    }

    fn compact(&self, n: usize, publisher: &Publisher, staged: &[Had]) -> Published {
        self.compact_with(n, Some(ask(publisher, staged))).1
    }

    /// The names in the staging directory; none when it is not there.
    fn staging(&self) -> Option<Vec<String>> {
        let entries = fs::read_dir(self.dir.join(STAGING_DIR)).ok()?;
        let names = entries.map(|e| e.unwrap().file_name().into_string().unwrap());
        Some(sorted(names.collect()))
    }

    /// Which of the three commits have their label.
    fn labels(&self) -> [bool; 3] {
        [0, 1, 2].map(|n| match self.label(n) {
            Label::None => false,
            label => {
                assert_eq!(label, known());
                true
            }
        })
    }

    fn table(&self) -> Opened {
        Table::serving(&self.dir, &read_record(&self.dir).unwrap().unwrap())
    }

    /// What the serving table has for commit `n`, as a process takes it that
    /// has just started.
    fn recorded(&self, n: usize) -> Option<Expected> {
        let rec = read_record(&self.dir).unwrap().unwrap();
        let recorded = Recorded::serving(&self.dir, &rec).unwrap();
        assert_eq!(format!("{recorded:?}"), "Recorded { .. }");
        let tree = tree();
        let view = View::new(REPO, &self.commits[n].0, &tree.listing);
        Expected::recorded(&recorded, view).unwrap()
    }

    /// Why the table that serves is off.
    fn off(&self) -> LogKind {
        match self.table() {
            Opened::Off(why) => why.for_log().kind,
            Opened::On(_) => panic!("it is on"),
        }
    }

    /// The directory of the segment whose table serves.
    fn serving(&self) -> PathBuf {
        let rec = read_record(&self.dir).unwrap().unwrap();
        let top = rec.overlay.as_ref().map_or(&rec.base.dir, |o| &o.dir);
        self.dir.join(top)
    }

    fn base(&self) -> PathBuf {
        self.dir
            .join(read_record(&self.dir).unwrap().unwrap().base.dir)
    }

    /// What is said of `Open` in `use.go` of commit `n`.
    fn label(&self, n: usize) -> Label {
        let table = match self.table() {
            Opened::On(table) => table,
            Opened::Off(_) => return Label::None,
        };
        let tree = tree();
        let view = View::new(REPO, &self.commits[n].0, &tree.listing);
        let (commit, event) = table.commit(view);
        assert!(event.is_none());
        let Some(commit) = commit else {
            return Label::None;
        };
        let (label, event) = table::lookup(&commit, view, "use.go", 2..6);
        assert!(event.is_none());
        label
    }
}

/// What the store has for commit `n`.
fn stored(n: usize) -> Produced {
    Produced::new([n as u8; 32], [])
}

/// A commit that was staged, and what the store has for it.
#[derive(Clone)]
struct Had {
    expected: Arc<Expected>,
    now: Produced,
    name: String,
}

impl Had {
    fn of(staged: &Staged, n: usize) -> Had {
        let written = staged.written().for_log();
        assert_eq!(written.kind, LogKind::Staged);
        Had {
            expected: Arc::new(staged.expected()),
            now: stored(n),
            name: written.file().unwrap().to_string(),
        }
    }
}

fn ask<'a>(publisher: &'a Publisher, staged: &[Had]) -> Request<'a> {
    let each = staged.iter();
    each.fold(publisher.request(), |r, s| r.again(&s.expected, &s.now))
}

/// The label of a commit that has precise data.
fn known() -> Label {
    Label::Places(vec![place("a.go", 5..9)])
}

fn tree() -> Tree {
    Tree::new(&[("a.go", b"func Open() {}\n"), ("use.go", b"x.Open()\n")])
}

fn prepared(commit: &str) -> Prepared {
    let bytes = index(&[
        doc("a.go", UTF8, &[occ(&[0, 5, 9], SYM, DEF)]),
        doc("use.go", UTF8, &[occ(&[0, 2, 6], SYM, 0)]),
    ]);
    let (_d, s) = store();
    file_indexes(&s, REPO, commit, &[("x.scip", "", &bytes)]);
    match tree().prepare(&s, REPO, commit) {
        Outcome::Prepared(p) => p,
        other => panic!("{other:?}"),
    }
}

fn start(dir: &Path) -> Publisher {
    let (publisher, event) = Publisher::start(dir);
    assert!(event.is_none());
    publisher
}

/// That all of it was published.
#[track_caller]
fn whole(published: Published) {
    let (events, repair) = told(published);
    let events: Vec<_> = events.iter().map(LogRecord::text).collect();
    assert_eq!((events, repair), (vec![], None));
}

/// What the operator is told, and which commits are to be staged again if a
/// repair is wanted.
fn told(published: Published) -> (Vec<LogRecord>, Option<Vec<usize>>) {
    let events = published.events.into_iter().map(|e| e.for_log()).collect();
    (events, published.repair.map(|r| r.stage_again().to_vec()))
}

fn name(staged: &Had) -> String {
    staged.name.clone()
}

/// The prepared files in `dir`: the inode and size of each.
fn files(dir: &Path) -> BTreeMap<String, (u64, u64)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return BTreeMap::new();
    };
    let entries = entries.map(|e| e.unwrap());
    let named = entries.map(|e| (e.file_name().into_string().unwrap(), e.metadata().unwrap()));
    named
        .filter(|(name, _)| name.ends_with(".lfprep"))
        .map(|(name, m)| (name, (m.ino(), m.len())))
        .collect()
}

/// The files of each row of the table in `dir` and whether each is in the
/// base, by the format that `scip_table.rs` gives.
fn rows(dir: &Path) -> Vec<Vec<(String, bool)>> {
    let b = fs::read(dir.join(TABLE_FILE)).unwrap();
    let u32_at = |at: usize| u32::from_le_bytes(b[at..at + 4].try_into().unwrap()) as usize;
    let rows = u32_at(12);
    let file = |n: usize| {
        let at = 96 + 40 * rows + 48 * n;
        let name = b[at..at + 32].try_into().unwrap();
        (file_name(&name), b[at + 40] == 1)
    };
    let row = |r: usize| {
        let (first, count) = (u32_at(96 + 40 * r + 32), u32_at(96 + 40 * r + 36));
        (first..first + count).map(file).collect()
    };
    let mut rows: Vec<_> = (0..rows).map(row).collect();
    rows.sort();
    rows
}

fn sorted<T: Ord>(mut v: Vec<T>) -> Vec<T> {
    v.sort();
    v
}

// ------------------------------------------------------------------- tests

/// A commit that the base has files for costs an update a row and no bytes.
#[test]
fn an_update_does_not_copy_stored_scip_bytes() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let first = fx.stage(&publisher, 0);
    whole(fx.index(1, &publisher, std::slice::from_ref(&first)));
    let base = fx.base();
    let before = files(&base);
    assert_eq!(before.keys().collect::<Vec<_>>(), [&name(&first)]);
    assert_eq!(rows(&base), [[(name(&first), false)]]);
    assert_eq!(fx.label(0), known());

    let written = bytes_written_for_test();
    let second = fx.stage(&publisher, 1);
    whole(fx.update(2, &publisher, &[first.clone(), second.clone()]));
    let overlay = fx.serving();
    assert_ne!(overlay, base);
    let want = sorted(vec![
        vec![(name(&first), true)],
        vec![(name(&second), false)],
    ]);
    assert_eq!(rows(&overlay), want);
    // The same inode, and one file more in the whole index directory.
    assert_eq!(files(&base), before);
    let new = files(&overlay);
    assert_eq!(new.keys().collect::<Vec<_>>(), [&name(&second)]);
    let size = new[&name(&second)].1;
    assert_eq!(bytes_written_for_test() - written, size);
    for n in [0, 1] {
        assert_eq!(fx.label(n), known(), "{n}");
    }
}

/// The staged file goes once it is linked, and the third generation links it
/// from the second, which it replaces.
#[test]
fn a_file_of_the_replaced_overlay_is_linked_again() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    whole(fx.index(1, &publisher, &[]));
    let staged = fx.staged(&publisher, &[0, 1]);
    whole(fx.update(2, &publisher, &staged));
    assert_eq!(fx.staging(), None);
    let second = fx.serving();
    let before = files(&second);
    assert_eq!(before.len(), 2);

    let written = bytes_written_for_test();
    whole(fx.update(3, &publisher, &staged));
    assert!(!second.exists());
    assert_eq!(files(&fx.serving()), before);
    assert_eq!(bytes_written_for_test(), written);
    assert_eq!(fx.labels(), [true, true, false]);
}

thread_local! {
    static LINKS: Cell<usize> = const { Cell::new(0) };
}

fn is_probe(to: &Path) -> bool {
    let name = to.file_name().unwrap().to_str().unwrap();
    name.starts_with(".lanternfish-tmp-")
}

/// A file system without hard links.
fn no_links(_: &Path, _: &Path) -> io::Result<()> {
    LINKS.set(LINKS.get() + 1);
    Err(io::Error::from_raw_os_error(libc::EPERM))
}

/// Links work at the start only.
fn no_links_later(from: &Path, to: &Path) -> io::Result<()> {
    match is_probe(to) {
        true => fs::hard_link(from, to),
        false => no_links(from, to),
    }
}

/// A "link" that takes the room of the file again.
fn links_are_copies(from: &Path, to: &Path) -> io::Result<()> {
    fs::copy(from, to).map(|_| ())
}

/// Links work, and then the table cannot be put under its name.
fn no_table(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)?;
    if !is_probe(to) {
        fs::create_dir_all(to.with_file_name(TABLE_FILE))?;
    }
    Ok(())
}

#[test]
fn a_file_system_without_links_turns_scip_off_once() {
    let fx = Fx::new();
    let good = start(&fx.dir);
    let first = fx.staged(&good, &[0]);
    whole(fx.index(1, &good, &first));
    assert_eq!(fx.labels(), [true, false, false]);

    let (publisher, event) = Publisher::start_linking_with_for_test(&fx.dir, no_links);
    let event = event.expect("the operator is told").for_log();
    assert_eq!(event.kind, LogKind::ScipNotWritten);
    assert_eq!(event.kind.as_str(), "scip_not_written");
    assert_eq!(LINKS.get(), 1);
    // The scratch files are gone.
    assert_eq!(fx.staging(), None);

    // From here on nothing is tried or said, and what the base has is off too.
    let refused = publisher.stage(&fx.prepared(1), Produced::default());
    assert!(matches!(refused, Err(StageError::Off)));
    whole(fx.update(1, &publisher, &first));
    assert_eq!(fx.labels(), [false; 3]);
    whole(fx.update(2, &publisher, &first));
    assert_eq!(fx.labels(), [false; 3]);
    whole(fx.compact(2, &publisher, &first));
    assert_eq!(fx.labels(), [false; 3]);
    assert_eq!(fx.off(), LogKind::NoTable);
    assert_eq!(LINKS.get(), 1);
    assert_eq!(fx.staging(), None);

    let (_, event) = Publisher::start_linking_with_for_test(&fx.dir, links_are_copies);
    assert_eq!(event.unwrap().for_log().kind, LogKind::ScipNotWritten);
}

#[test]
fn an_overlay_without_its_scip_file_serves_no_base_entry() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0]);
    whole(fx.index(1, &publisher, &staged));
    let base = fx.base();
    let before = files(&base);
    let second = fx.staged(&publisher, &[1]);
    // The first commit is still served, and has no row.
    whole(fx.update(2, &publisher, &second));
    assert_eq!(fx.labels(), [false, true, false]);
    // Nor when the overlay has no table at all.
    whole(fx.update(2, &publisher, &[]));
    assert_eq!(fx.off(), LogKind::NoTable);
    assert_eq!(fx.labels(), [false; 3]);
    // The base has its file and its table all the while.
    assert_eq!(files(&base), before);
    assert_eq!(rows(&base), [[(name(&staged[0]), false)]]);
}

/// Also when nothing but that changed since the base, which then has a table
/// that must not serve; and when nobody asks for precise data any more.
#[test]
fn a_withdrawn_index_is_gone_at_the_next_publish() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0, 1]);
    whole(fx.index(2, &publisher, &staged));
    assert_eq!(fx.labels(), [true, true, false]);
    let base = fx.base();

    whole(fx.update(2, &publisher, &staged[1..]));
    assert_eq!(fx.labels(), [false, true, false]);
    assert_eq!(rows(&fx.serving()), [[(name(&staged[1]), true)]]);
    whole(fx.update(3, &publisher, &staged[..1]));
    assert_eq!(fx.labels(), [true, false, false]);
    whole(fx.update(2, &publisher, &[]));
    assert_eq!(fx.labels(), [false; 3]);
    // The base alone serves again once it says what was asked for.
    whole(fx.update(2, &publisher, &staged));
    assert_eq!(fx.serving(), base);
    assert_eq!(fx.labels(), [true, true, false]);
    whole(fx.update_with(2, None).1);
    assert_eq!(fx.labels(), [false; 3]);

    whole(fx.compact(2, &publisher, &staged[1..]));
    assert_eq!(fx.labels(), [false, true, false]);
    assert_eq!(rows(&fx.base()), [[(name(&staged[1]), false)]]);
}

/// Every path in `dir`, and a hash of each file's bytes. Not of locks, which
/// name a process, nor of the manifest's copy, which names the mirror.
fn content(dir: &Path) -> Vec<(String, String)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, String)>) {
        for e in fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            let name = path.strip_prefix(root).unwrap().to_str().unwrap();
            if path.is_dir() {
                walk(root, &path, out);
                out.push((name.into(), "a directory".into()));
                continue;
            }
            let mut bytes = fs::read(&path).unwrap();
            if name == CURRENT_FILE {
                let mut v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                v.as_object_mut().unwrap().remove("manifest").unwrap();
                bytes = v.to_string().into_bytes();
            }
            if name.starts_with("manifests/") || name.ends_with(".lock") {
                bytes.clear();
            }
            let hash = blake3::hash(&bytes).to_hex()[..16].to_string();
            out.push((name.into(), hash));
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    sorted(out)
}

/// The hashes are of what the commit before this module wrote for the same
/// steps: every file, `nav.lfnav` with them.
#[test]
fn publishing_without_scip_writes_what_it_wrote_before() {
    const BEFORE: [&str; 4] = [
        "9cc76cafa2de8a8ac0e6f4111c12f79834c8f0b717f6208b41cba179cf0757e3",
        "d3ae34c005e1d76c75ef908e5a37148bf019cb3fec46de119e8d41abeb9d20bd",
        "d5183a5de90c0e17c4bc62d1a4c69a04909eb4af97afa2d942a9c301386b47cc",
        "6ecc2710549206eb1cc8a0a980d005e9217b47e6db10f6311b9506b67fa5b148",
    ];
    for asks in [false, true] {
        let mut fx = Fx::new();
        fx.nav = Some(NavBuild::in_process());
        let publisher = asks.then(|| start(&fx.dir));
        let scip = || publisher.as_ref().map(Publisher::request);
        let seen = |(_, published): (IndexStats, Published), step: usize| {
            whole(published);
            let now = content(&fx.dir);
            let hash = blake3::hash(format!("{now:?}").as_bytes()).to_hex();
            assert_eq!(hash.as_str(), BEFORE[step], "{asks} {step}: {now:#?}");
        };
        seen(fx.index_with(1, scip()), 0);
        seen(fx.update_with(2, scip()), 1);
        seen(fx.update_with(1, scip()), 2);
        seen(fx.compact_with(1, scip()), 3);
    }
}

/// A build's statistics are no place for what is for operators only.
#[test]
fn the_statistics_of_a_publish_do_not_depend_on_scip() {
    let runs = [false, true].map(|with| {
        let fx = Fx::new();
        let publisher = start(&fx.dir);
        let publish = |step: &dyn Fn(Option<Request>) -> (IndexStats, Published), of: &[usize]| {
            let staged = fx.staged(&publisher, of);
            step(with.then(|| ask(&publisher, &staged)))
        };
        let made = [
            publish(&|scip| fx.index_with(1, scip), &[0]),
            publish(&|scip| fx.update_with(2, scip), &[0, 1]),
            publish(&|scip| fx.compact_with(2, scip), &[0]),
        ];
        made.map(|(stats, published)| {
            whole(published);
            (stats.index_bytes, stats.extra)
        })
    });
    assert_eq!(runs[0], runs[1]);
}

#[test]
fn updates_and_a_compaction_give_the_table_of_a_build_from_scratch() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0]);
    whole(fx.index(1, &publisher, &staged));
    let mut staged = [staged, fx.staged(&publisher, &[1])].concat();
    whole(fx.update(2, &publisher, &staged));
    staged.extend(fx.staged(&publisher, &[2]));
    whole(fx.update(3, &publisher, &staged));
    let before = bytes_written_for_test();
    // In another order, too.
    staged.reverse();
    whole(fx.compact(3, &publisher, &staged));
    assert_eq!(bytes_written_for_test(), before);

    let scratch = Fx::new();
    assert_eq!(scratch.commits, fx.commits);
    let publisher = start(&scratch.dir);
    let staged = scratch.staged(&publisher, &[0, 1, 2]);
    whole(scratch.index(3, &publisher, &staged));
    let table = |fx: &Fx| fs::read(fx.base().join(TABLE_FILE)).unwrap();
    assert_eq!(table(&fx), table(&scratch));
    for fx in [&fx, &scratch] {
        assert_eq!(fx.labels(), [true; 3]);
        assert_eq!(files(&fx.base()).len(), 3);
        assert_eq!(fx.staging(), None);
    }
    // And over a generation that is there: a base of its own.
    let staged = scratch.staged(&publisher, &[0, 1, 2]);
    whole(scratch.index(3, &publisher, &staged));
    assert_ne!(scratch.base(), scratch.dir.join("."));
    assert_eq!(table(&fx), table(&scratch));
}

/// The base's table would serve, and must not. A repair with links that work
/// puts everything in place.
#[test]
fn a_link_that_fails_publishes_the_segment_with_precise_data_off() {
    let fx = Fx::new();
    let good = start(&fx.dir);
    let (bad, event) = Publisher::start_linking_with_for_test(&fx.dir, no_links_later);
    assert!(event.is_none());
    let failed = |published: Published, again: &[usize]| {
        let (events, repair) = told(published);
        let kinds: Vec<_> = events.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [LogKind::ScipNotWritten]);
        assert_eq!(repair.as_deref(), Some(again));
        assert_eq!(fx.off(), LogKind::NoTable);
        assert_eq!(fx.labels(), [false; 3]);
    };
    let mut staged = fx.staged(&good, &[0]);
    failed(fx.index(1, &bad, &staged), &[]);
    // The base's refs are those of the manifest, and it has no table.
    whole(fx.update(1, &good, &staged));
    assert_eq!(fx.labels(), [true, false, false]);
    whole(fx.compact(1, &good, &staged));

    staged.extend(fx.staged(&good, &[1]));
    failed(fx.update(2, &bad, &staged), &[]);
    assert_eq!(fx.staging(), Some(vec![name(&staged[1])]));
    whole(fx.update(2, &good, &staged));
    assert_eq!(fx.labels(), [true, true, false]);
    assert_eq!(fx.staging(), None);

    // The second file is in the overlay that goes and nowhere else.
    staged.extend(fx.staged(&good, &[2]));
    failed(fx.update(3, &bad, &staged), &[1]);
    let (events, repair) = told(fx.update(3, &good, &staged));
    assert_eq!(events[0].kind, LogKind::LeftOut);
    assert_eq!(repair, Some(vec![1]));
    assert_eq!(fx.labels(), [true, false, true]);
    staged[1] = fx.stage(&good, 1);
    whole(fx.update(3, &good, &staged));
    assert_eq!(fx.labels(), [true; 3]);
}

#[test]
fn a_table_that_cannot_be_written_leaves_precise_data_off() {
    let fx = Fx::new();
    let good = start(&fx.dir);
    let (bad, event) = Publisher::start_linking_with_for_test(&fx.dir, no_table);
    assert!(event.is_none());
    let mut staged = fx.staged(&good, &[0]);
    whole(fx.index(1, &good, &staged));
    staged.extend(fx.staged(&good, &[1]));
    let (events, repair) = told(fx.update(2, &bad, &staged));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, LogKind::ScipNotWritten);
    assert_eq!(repair, Some(vec![]));
    assert_eq!(fx.labels(), [false; 3]);

    // The link that was made is enough for the repair.
    fs::remove_dir_all(fx.dir.join(STAGING_DIR)).unwrap();
    whole(fx.update(2, &good, &staged));
    assert_eq!(fx.labels(), [true, true, false]);
}

/// One that is not whole, one that is not there, a link in its place, another
/// commit's under its name; staged, and in the base.
#[test]
fn a_bad_file_costs_its_own_commit_only() {
    type Harm = fn(&Path);
    let harms: [(&str, Harm); 4] = [
        ("changed", |p| {
            let mut b = fs::read(p).unwrap();
            *b.last_mut().unwrap() ^= 1;
            fs::write(p, b).unwrap();
        }),
        ("gone", |p| fs::remove_file(p).unwrap()),
        ("a link", |p| {
            let to = p.with_extension("aside");
            fs::rename(p, &to).unwrap();
            symlink(to, p).unwrap();
        }),
        ("another's", |p| {
            let other = prepared(&"9".repeat(40))
                .write_file(p.parent().unwrap())
                .unwrap();
            fs::rename(p.with_file_name(file_name(&other.name)), p).unwrap();
        }),
    ];
    for (what, harm) in harms {
        let fx = Fx::new();
        let publisher = start(&fx.dir);
        let mut staged = fx.staged(&publisher, &[0, 1]);
        let bad = name(&staged[1]);
        let left_out = |published: Published| {
            let (events, repair) = told(published);
            assert_eq!(events.len(), 1, "{what}");
            assert_eq!(events[0].kind, LogKind::LeftOut, "{what}");
            let text = events[0].text();
            assert!(text.contains(&fx.commits[1].0), "{what}: {text}");
            assert!(!text.contains(&fx.commits[0].0), "{what}: {text}");
            assert_eq!(repair, Some(vec![1]), "{what}");
            assert_eq!(fx.labels(), [true, false, false], "{what}");
        };
        harm(&fx.dir.join(STAGING_DIR).join(&bad));
        left_out(fx.index(2, &publisher, &staged));
        assert!(!files(&fx.base()).contains_key(&bad), "{what}");

        staged[1] = fx.stage(&publisher, 1);
        whole(fx.update(2, &publisher, &staged));
        whole(fx.compact(2, &publisher, &staged));
        assert_eq!(fx.labels(), [true, true, false], "{what}");
        // Found though nothing else changed, and mended from a new file.
        harm(&fx.base().join(&bad));
        left_out(fx.update(2, &publisher, &staged));
        staged[1] = fx.stage(&publisher, 1);
        whole(fx.update(2, &publisher, &staged));
        let want = sorted(vec![
            vec![(name(&staged[0]), true)],
            vec![(bad.clone(), false)],
        ]);
        assert_eq!(rows(&fx.serving()), want, "{what}");
        assert_eq!(fx.labels(), [true, true, false], "{what}");
    }
}

/// A row that no table can have is told, and is no reason for a repair.
#[test]
fn a_commit_that_is_asked_for_twice_is_left_out_alone() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0, 1, 1]);
    let (events, repair) = told(fx.index(2, &publisher, &staged));
    assert_eq!((events.len(), repair), (1, None));
    assert_eq!(events[0].kind, LogKind::LeftOut);
    assert_eq!(fx.labels(), [true, false, false]);
    assert_eq!(files(&fx.base()).len(), 1);
}

#[test]
fn a_staged_file_goes_when_it_is_published() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0, 1, 2]);
    assert_eq!(fx.staging().unwrap().len(), 3);
    // What a killed writer left goes at once.
    let left = ".lanternfish-tmp-lfprep-0123456789abcdef";
    let staging = fx.dir.join(STAGING_DIR);
    fs::write(staging.join(left), b"left").unwrap();
    whole(fx.index(3, &publisher, &staged[..1]));
    let others = sorted(vec![name(&staged[1]), name(&staged[2])]);
    assert_eq!(fx.staging(), Some(others));
    let request = ask(&publisher, &staged[..1]);
    let request = request.give_up(&staged[1].expected);
    whole(
        fx.index_with(3, Some(request.give_up(&staged[2].expected)))
            .1,
    );
    assert_eq!(fx.staging(), None);

    // Strip takes those that a live table has, and leaves what may be for the
    // next publish.
    let again = fx.staged(&publisher, &[0, 1]);
    fs::write(staging.join(left), b"left").unwrap();
    let report = nav::strip(&fx.dir).unwrap();
    let want = [left, &name(&again[0])].map(|n| format!("{STAGING_DIR}/{n}"));
    assert_eq!(sorted(report.removed), sorted(want.to_vec()));
    assert_eq!(fx.staging(), Some(vec![name(&again[1])]));
    assert_eq!(fx.labels(), [true, false, false]);
}

/// Entries of the staging directory that are not ours, and one that is a link
/// to a directory of someone else's.
#[test]
fn cleanup_of_staged_files_takes_nothing_else() {
    let hex = "ab".repeat(32);
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0]);
    let staging = fx.dir.join(STAGING_DIR);
    let names = [
        "notes".to_string(),
        TABLE_FILE.to_string(),
        format!("{hex}.lfprep.bak"),
        format!("{}.lfprep", &hex[1..]),
    ];
    for name in &names {
        fs::write(staging.join(name), b"theirs").unwrap();
    }
    let inside = staging.join(format!("{hex}.lfprep"));
    fs::create_dir(&inside).unwrap();
    symlink(
        staging.join("notes"),
        staging.join(format!("{}.lfprep", "cd".repeat(32))),
    )
    .unwrap();
    let before = fx.staging().unwrap().len();
    whole(fx.index(1, &publisher, &staged));
    whole(fx.update(2, &publisher, &staged));
    whole(fx.compact(2, &publisher, &staged));
    nav::strip(&fx.dir).unwrap();
    assert_eq!(fx.staging().unwrap().len(), before - 1);
    for name in &names {
        assert_eq!(fs::read(staging.join(name)).unwrap(), b"theirs", "{name}");
    }

    let theirs = fx.root.join("theirs");
    fs::rename(&staging, &theirs).unwrap();
    let file = theirs.join(".lanternfish-tmp-lfprep-0123456789abcdef");
    fs::write(&file, b"theirs").unwrap();
    symlink(&theirs, &staging).unwrap();
    let refused = publisher.stage(&fx.prepared(1), Produced::default());
    assert!(matches!(refused, Err(StageError::Write(_))));
    whole(fx.update(3, &publisher, &staged));
    nav::strip(&fx.dir).unwrap();
    assert!(file.exists() && inside_of(&theirs, &hex).is_dir());
    assert_eq!(fx.labels(), [true, false, false]);
}

fn inside_of(dir: &Path, hex: &str) -> PathBuf {
    dir.join(format!("{hex}.lfprep"))
}

// -------------------------------------------------------------------- kill

/// Set in the child of the test below: the directory of the fixture, the
/// verb, and the commits.
const CHILD: &str = "LANTERNFISH_TEST_SCIP_PUBLISH";

/// What is published by a run that is killed, as a process does that has just
/// started: it stages all that it asks for.
fn run(fx: &Fx, verb: &str) -> Published {
    let publisher = start(&fx.dir);
    match verb {
        "first" => fx.index(2, &publisher, &fx.staged(&publisher, &[1])),
        "rebuild" => fx.index(3, &publisher, &fx.staged(&publisher, &[1, 2])),
        "update" => fx.update(3, &publisher, &fx.staged(&publisher, &[1, 2])),
        "compact" => fx.compact(2, &publisher, &fx.staged(&publisher, &[1])),
        other => panic!("{other}"),
    }
}

fn child(fx: &Fx, verb: &str, seam: (&str, &str)) -> Output {
    let commits = serde_json::to_string(&(&fx.root, verb, &fx.commits)).unwrap();
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "--nocapture"])
        .arg("a_kill_at_any_point_leaves_one_generation_whole")
        .env(CHILD, commits)
        .env(seam.0, seam.1)
        .output()
        .unwrap()
}

/// Killed at every point of a publish, in each way there is to publish. The
/// first commit has its data withdrawn, the second keeps it and the third, if
/// it is there, is new: the labels tell the generations apart, and a new
/// segment that answered by an old table.
#[test]
fn a_kill_at_any_point_leaves_one_generation_whole() {
    if let Ok(v) = std::env::var(CHILD) {
        type Asked = (PathBuf, String, Vec<(String, String)>);
        let (root, verb, commits): Asked = serde_json::from_str(&v).unwrap();
        whole(run(&Fx::at(root, commits, None), &verb));
        return;
    }
    let before = |verb: &str| {
        let fx = Fx::new();
        if verb != "first" {
            let publisher = start(&fx.dir);
            let first = fx.staged(&publisher, &[0]);
            whole(fx.index(1, &publisher, &first));
            let both = [first, fx.staged(&publisher, &[1])].concat();
            whole(fx.update(2, &publisher, &both));
            assert_eq!(fx.labels(), [true, true, false]);
        }
        fx
    };
    let verbs = ["first", "rebuild", "update", "compact"];
    // Each verb by itself: they share nothing.
    std::thread::scope(|threads| {
        for verb in verbs {
            threads.spawn(move || kill_everywhere(verb, &before));
        }
    });
}

fn kill_everywhere(verb: &str, before: &dyn Fn(&str) -> Fx) {
    let new = [false, true, matches!(verb, "rebuild" | "update")];
    let generation = |fx: &Fx| read_record(&fx.dir).unwrap().map(|r| r.generation);
    let fx = before(verb);
    let out = child(&fx, verb, (TEST_COUNT_FAULTS_ENV, "1"));
    assert!(out.status.success(), "{out:?}");
    assert_eq!(fx.labels(), new, "{verb}");
    let err = String::from_utf8_lossy(&out.stderr);
    let points: Vec<&str> = err
        .lines()
        .filter_map(|l| l.strip_prefix("FAULT ")?.split(' ').nth(1))
        .collect();
    for point in [
        "scip_prepared_tmp_written",
        "scip_staged",
        "scip_linked",
        "scip_table_tmp_written",
        "scip_table_written",
        "publish_tmp_written",
        "after_publish",
        "scip_staged_removed",
    ] {
        assert!(points.contains(&point), "{verb}: {point}: {points:?}");
    }
    let published = points.iter().position(|p| *p == "after_publish").unwrap();

    for (k, point) in points.iter().enumerate() {
        let what = format!("{verb} at {k} {point}");
        let fx = before(verb);
        let old = generation(&fx);
        let out = child(&fx, verb, (TEST_CRASH_AT_ENV, &k.to_string()));
        assert_eq!(out.status.signal(), Some(9), "{what}: {out:?}");
        wait_for_writer_lock(&fx.dir);
        if k < published {
            assert_eq!(generation(&fx), old, "{what}");
            if old.is_some() {
                assert_eq!(fx.labels(), [true, true, false], "{what}");
            }
        } else {
            assert_ne!(generation(&fx), old, "{what}");
            assert_eq!(fx.labels(), new, "{what}");
        }
        // The next run is not in the way of what is left, and leaves nothing.
        whole(run(&fx, verb));
        assert_eq!(fx.labels(), new, "{what}");
        assert_eq!(fx.staging(), None, "{what}");
        let rec = read_record(&fx.dir).unwrap().unwrap();
        let live = usize::from(rec.base.dir != ".") + usize::from(rec.overlay.is_some());
        let there = fs::read_dir(fx.dir.join(SEGMENTS_DIR)).map_or(0, |d| d.count());
        assert_eq!(there, live, "{what}");
    }
}

/// One who is about to stage waits for the one who does, and a publish that
/// meanwhile cannot remove what it is done with goes on.
#[test]
fn staging_and_publishing_do_not_stop_each_other() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0]);
    let held = fs::File::open(fx.dir.join(STAGING_DIR)).unwrap();
    held.lock().unwrap();
    whole(fx.index(1, &publisher, &staged));
    assert_eq!(fx.labels(), [true, false, false]);
    assert_eq!(fx.staging(), Some(vec![name(&staged[0])]));
    std::thread::scope(|threads| {
        let other = threads.spawn(|| fx.stage(&publisher, 1));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!other.is_finished());
        drop(held);
        let both = [staged[0].clone(), other.join().unwrap()];
        whole(fx.update(2, &publisher, &both));
    });
    assert_eq!(fx.labels(), [true, true, false]);
    assert_eq!(fx.staging(), None);
}

/// Work that was staged after the request was made is for the next one, also
/// when it is the file that this publish links or gives up.
#[test]
fn a_file_staged_while_a_publish_runs_survives_it() {
    let fx = Rc::new(Fx::new());
    let publisher = Rc::new(start(&fx.dir));
    let staged = fx.staged(&publisher, &[0]);
    let meanwhile = |n: usize| {
        let (fx, publisher) = (fx.clone(), publisher.clone());
        at_begin_for_test(move || drop(fx.stage(&publisher, n)));
    };
    meanwhile(1);
    whole(fx.index(1, &publisher, &staged));
    assert_eq!(fx.staging().unwrap().len(), 1);
    let second = fx.stage(&publisher, 1);
    assert_eq!(fx.staging(), Some(vec![name(&second)]));
    whole(fx.update(2, &publisher, &staged));
    assert_eq!(fx.staging(), Some(vec![name(&second)]));
    whole(fx.compact(2, &publisher, &staged));
    assert_eq!(fx.staging(), Some(vec![name(&second)]));

    // Given up, and then staged again: that is another file.
    meanwhile(1);
    let request = ask(&publisher, &staged).give_up(&second.expected);
    whole(fx.update_with(2, Some(request)).1);
    assert_eq!(fx.staging(), Some(vec![name(&second)]));
    whole(fx.update(2, &publisher, &[staged[0].clone(), second]));
    assert_eq!(fx.labels(), [true, true, false]);
    assert_eq!(fx.staging(), None);
}

#[test]
fn a_publish_without_a_request_leaves_staging_alone() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0, 1, 2]);
    let all = fx.staging();
    assert_eq!(all.as_ref().unwrap().len(), 3);
    whole(fx.index_with(1, None).1);
    assert_eq!(fx.staging(), all);
    whole(fx.update_with(2, None).1);
    assert_eq!(fx.staging(), all);
    whole(fx.compact_with(2, None).1);
    assert_eq!(fx.staging(), all);
    whole(fx.index_with(2, None).1);
    assert_eq!(fx.staging(), all);
    whole(fx.update(3, &publisher, &staged));
    assert_eq!(fx.labels(), [true; 3]);
    assert_eq!(fx.staging(), None);
}

#[test]
fn a_given_up_file_goes_and_no_other() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0, 1, 2]);
    let request = publisher.request().give_up(&staged[1].expected);
    whole(fx.index_with(3, Some(request)).1);
    let left = sorted(vec![name(&staged[0]), name(&staged[2])]);
    assert_eq!(fx.staging(), Some(left.clone()));

    // One that is asked for as well, and cannot be published, is wanted.
    let (bad, _) = Publisher::start_linking_with_for_test(&fx.dir, no_links_later);
    let request = ask(&bad, &staged[..1]).give_up(&staged[0].expected);
    let (events, repair) = told(fx.update_with(3, Some(request)).1);
    assert_eq!((events.len(), repair), (1, Some(vec![])));
    assert_eq!(fx.staging(), Some(left));

    // The base has the file, so the staged one is not linked: it stays until
    // it is given up.
    whole(fx.compact(3, &publisher, &staged[..1]));
    fx.stage(&publisher, 0);
    let left = sorted(vec![name(&staged[0]), name(&staged[2])]);
    whole(fx.update(3, &publisher, &staged[..1]));
    assert_eq!(fx.staging(), Some(left));
    let request = ask(&publisher, &staged[..1]).give_up(&staged[0].expected);
    whole(fx.update_with(3, Some(request)).1);
    assert_eq!(fx.staging(), Some(vec![name(&staged[2])]));
    assert_eq!(fx.labels(), [true, false, false]);
}

/// A directory cannot be linked, and says nothing of the file system.
#[test]
fn a_directory_in_a_staged_files_place_costs_its_own_commit_only() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0, 1]);
    let path = fx.dir.join(STAGING_DIR).join(name(&staged[1]));
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    let (events, repair) = told(fx.index(2, &publisher, &staged));
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, LogKind::LeftOut);
    assert!(events[0].text().contains(&fx.commits[1].0));
    assert!(!events[0].text().contains(&fx.commits[0].0));
    assert_eq!(repair, Some(vec![1]));
    assert_eq!(fx.labels(), [true, false, false]);
    assert!(path.is_dir());
}

/// Neither when the base serves alone nor when an overlay names its files, nor
/// when files are linked again from the overlay that is replaced. A publisher
/// that has just started knows no file, and reads each once.
#[test]
fn an_update_does_not_read_files_that_were_verified() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let mut staged = fx.staged(&publisher, &[0]);
    let read = |what: &dyn Fn() -> Published| {
        let before = files_read_for_test();
        whole(what());
        files_read_for_test() - before
    };
    assert_eq!(read(&|| fx.index(1, &publisher, &staged)), 1);
    assert_eq!(read(&|| fx.update(1, &publisher, &staged)), 0);
    staged.push(fx.stage(&publisher, 1));
    // The new one only.
    assert_eq!(read(&|| fx.update(2, &publisher, &staged)), 1);
    assert_eq!(rows(&fx.serving()).len(), 2);
    assert_eq!(read(&|| fx.update(3, &publisher, &staged)), 0);
    assert_eq!(read(&|| fx.compact(3, &publisher, &staged)), 0);
    assert_eq!(read(&|| fx.update(2, &publisher, &staged)), 0);
    assert_eq!(rows(&fx.serving()).len(), 2);
    assert_eq!(fx.labels(), [true, true, false]);

    let publisher = start(&fx.dir);
    assert_eq!(read(&|| fx.update(3, &publisher, &staged)), 2);
    assert_eq!(read(&|| fx.update(2, &publisher, &staged)), 0);
}

/// Another has the staging directory when the publisher starts, and still at
/// the first publish. That says nothing of links.
#[test]
fn a_staging_directory_in_use_at_the_start_does_not_turn_scip_off() {
    let fx = Fx::new();
    let good = start(&fx.dir);
    let staged = fx.staged(&good, &[0]);
    let held = fs::File::open(fx.dir.join(STAGING_DIR)).unwrap();
    held.lock().unwrap();
    let (publisher, event) = Publisher::start_at_once_for_test(&fx.dir, no_links_later);
    assert_eq!(event.unwrap().for_log().kind, LogKind::ScipNotWritten);
    let (failing, event) = Publisher::start_at_once_for_test(&fx.dir, no_links);
    assert!(event.is_some());
    for asks in [&publisher, &failing] {
        let (events, repair) = told(fx.index(1, asks, &staged));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, LogKind::ScipNotWritten);
        assert_eq!(repair, Some(vec![]));
        assert_eq!(fx.off(), LogKind::NoTable);
    }
    assert_eq!(LINKS.get(), 0);
    drop(held);

    // The next one tries: once, and what comes of it stays.
    let (events, repair) = told(fx.update(1, &failing, &staged));
    assert_eq!((events.len(), repair), (1, None));
    assert_eq!(events[0].kind, LogKind::ScipNotWritten);
    assert_eq!(LINKS.get(), 1);
    whole(fx.update(1, &failing, &staged));
    let refused = failing.stage(&fx.prepared(1), stored(1));
    assert!(matches!(refused, Err(StageError::Off)));
    assert_eq!(LINKS.get(), 1);
    assert_eq!(fx.labels(), [false; 3]);

    let (events, repair) = told(fx.update(1, &publisher, &staged));
    // It could be tried, so it is linked, and that is what fails here.
    assert_eq!((events.len(), repair), (1, Some(vec![])));
    assert_eq!(LINKS.get(), 2);
    let (publisher, _) = Publisher::start_linking_with_for_test(&fx.dir, fs_link);
    whole(fx.update(1, &publisher, &staged));
    assert_eq!(fx.labels(), [true, false, false]);
}

fn fs_link(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)
}

/// The caller of `index_with_scip` holds the publish lock, which readers need.
/// What it could not remove goes with the next publish.
#[test]
fn a_build_under_the_publish_lock_does_not_wait_for_staging() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0]);
    let held = fs::File::open(fx.dir.join(STAGING_DIR)).unwrap();
    held.lock().unwrap();
    let (unknown, _) = Publisher::start_at_once_for_test(&fx.dir, fs_link);
    let before = pauses_for_test();
    // The first in the directory, and one over a generation.
    for _ in 0..2 {
        whole(fx.index(1, &publisher, &staged));
        assert_eq!(fx.labels(), [true, false, false]);
    }
    assert!(told(fx.index(1, &unknown, &staged)).1.is_some());
    assert_eq!(pauses_for_test(), before);
    assert_eq!(fx.staging(), Some(vec![name(&staged[0])]));
    // An update holds no lock that readers need.
    whole(fx.update(2, &publisher, &staged));
    assert!(pauses_for_test() > before);
    drop(held);
    whole(fx.update(1, &publisher, &staged));
    assert_eq!(fx.staging(), None);
    assert_eq!(fx.labels(), [true, false, false]);
}

/// A [`Staged`] value is taken by the publish that it is for, and what is
/// expected after that is good only for what the store has by then. The base
/// has the file all the while.
#[test]
fn a_withdrawn_commit_does_not_return_with_an_old_staged_value() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let (staged, old) = (fx.stage_once(&publisher, 0), fx.stage_once(&publisher, 0));
    let expected = staged.expected();
    let second = fx.stage(&publisher, 1);
    let request = publisher.request().staged(staged, &stored(0));
    let request = request.again(&second.expected, &second.now);
    whole(fx.index_with(2, Some(request)).1);
    assert_eq!(fx.labels(), [true, true, false]);
    whole(fx.update(2, &publisher, std::slice::from_ref(&second)));
    assert_eq!(fx.labels(), [false, true, false]);

    // The store has another index for it.
    let now = Produced::new([9; 32], []);
    let requests = [
        publisher.request().staged(old, &now),
        publisher.request().again(&expected, &now),
    ];
    for request in requests {
        let request = request.again(&second.expected, &second.now);
        let (events, repair) = told(fx.update_with(2, Some(request)).1);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, LogKind::LeftOut);
        assert_eq!(repair, Some(vec![0]));
        assert_eq!(fx.labels(), [false, true, false]);
        assert!(files(&fx.base()).contains_key(&Had::of(&fx.stage_once(&publisher, 0), 0).name));
    }
    // The store has the same one again, and says so.
    let request = publisher.request().again(&expected, &stored(0));
    whole(fx.update_with(2, Some(request)).1);
    assert_eq!(fx.labels(), [true, false, false]);
}

/// Names, sizes and paths are for the operator's log, by its one way out.
#[test]
fn what_staging_says_is_for_the_operator_only() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.stage_once(&publisher, 0);
    assert_eq!(format!("{:?}", staged.written()), "OperatorOnly(..)");
    assert_eq!(format!("{staged:?}"), "Staged { .. }");
    assert_eq!(format!("{:?}", staged.expected()), "Expected { .. }");
    let path = fx.dir.join(STAGING_DIR);
    fs::remove_dir_all(&path).unwrap();
    fs::write(&path, b"theirs").unwrap();
    let e = publisher.stage(&fx.prepared(1), stored(1)).unwrap_err();
    assert_eq!(format!("{e:?}"), "StageError(..)");
    let StageError::Write(why) = e else {
        panic!("another kind")
    };
    let why = why.for_log();
    assert_eq!(why.kind, LogKind::Staged);
    assert!(why.text().contains(STAGING_DIR) && why.text().contains(&fx.commits[1].0));
    let published = fx.index(1, &publisher, &[Had::of(&staged, 0)]);
    assert_eq!(format!("{published:?}"), "Published { .. }");
    assert_eq!(told(published).0.len(), 1);
}

/// A request for the commits `of`, as their files are recorded in the serving
/// table, with what the store has for each `now`.
fn carried<'a>(fx: &Fx, publisher: &'a Publisher, of: &[(usize, Produced)]) -> Request<'a> {
    of.iter().fold(publisher.request(), |request, (n, now)| {
        request.again(&fx.recorded(*n).unwrap(), now)
    })
}

/// Its commit has moved on, and no one has a value to give it up by.
#[test]
fn a_leftover_of_an_ended_process_goes_at_a_sweep() {
    let fx = Fx::new();
    fx.staged(&start(&fx.dir), &[0, 1]);
    let staging = fx.dir.join(STAGING_DIR);
    // Not of the exact name, or no regular file: not ours.
    let hex = "ab".repeat(32);
    let theirs = [
        "notes".to_string(),
        format!("{}.lfprep", hex.to_uppercase()),
    ];
    for name in &theirs {
        fs::write(staging.join(name), b"theirs").unwrap();
    }
    // Of other hex: where letter case does not count, the same is one name.
    let linked = "cd".repeat(32);
    symlink(staging.join("notes"), inside_of(&staging, &linked)).unwrap();
    let theirs = sorted([&theirs[..], &[format!("{linked}.lfprep")]].concat());

    let publisher = start(&fx.dir);
    let second = fx.stage(&publisher, 2);
    let request = ask(&publisher, std::slice::from_ref(&second));
    whole(fx.index_with(3, Some(request.sweep_leftovers())).1);
    assert_eq!(fx.staging(), Some(theirs));
    assert_eq!(fx.labels(), [false, false, true]);
}

/// Whole staged files whose names were changed to uppercase, and nothing at
/// the lowercase names. Where letter case does not count they answer to those,
/// and are still not ours. Every way to remove a staged file is tried.
#[test]
fn a_name_of_another_letter_case_is_not_ours() {
    let fx = Fx::new();
    let old = start(&fx.dir);
    let staged = fx.staged(&old, &[0, 1]);
    whole(fx.index(1, &old, &staged[..1]));
    fx.staged(&old, &[0]);
    let staging = fx.dir.join(STAGING_DIR);
    let upper = |name: &str| {
        let hex = name.strip_suffix(".lfprep").unwrap();
        format!("{}.lfprep", hex.to_uppercase())
    };
    let mut theirs = Vec::new();
    for had in &staged {
        let to = upper(&had.name);
        assert_ne!(to, had.name);
        fs::rename(staging.join(&had.name), staging.join(&to)).unwrap();
        theirs.push(to);
    }
    // One of mixed case, and one that looks like what a killed writer left.
    for name in [
        format!("{}.lfprep", "aB".repeat(32)),
        ".lanternfish-tmp-lfprep-FEDCBA9876543210".to_string(),
    ] {
        fs::write(staging.join(&name), b"theirs").unwrap();
        theirs.push(name);
    }
    let theirs = Some(sorted(theirs));
    assert_eq!(fx.staging(), theirs);

    // The live table names the first by its lowercase name.
    nav::strip(&fx.dir).unwrap();
    assert_eq!(fx.staging(), theirs, "strip");
    let publisher = start(&fx.dir);
    let request = ask(&publisher, &staged[..1]).sweep_leftovers();
    whole(fx.update_with(2, Some(request)).1);
    assert_eq!(fx.staging(), theirs, "sweep");
    let request = ask(&publisher, &staged[..1]).give_up(&staged[1].expected);
    whole(fx.update_with(3, Some(request)).1);
    assert_eq!(fx.staging(), theirs, "given up");
    // A new base: where the first answers to its name, it is linked from here.
    whole(fx.compact(3, &publisher, &staged[..1]));
    assert_eq!(fx.staging(), theirs, "linked");
    assert_eq!(fx.labels(), [true, false, false]);
}

/// Another has the staging directory at the sweep: the next publish removes
/// what it could not, but not what is asked for by then.
#[test]
fn a_sweep_that_could_not_remove_is_finished_by_the_next_publish() {
    let fx = Fx::new();
    let old = fx.staged(&start(&fx.dir), &[0, 1]);
    let publisher = start(&fx.dir);
    let held = fs::File::open(fx.dir.join(STAGING_DIR)).unwrap();
    held.lock().unwrap();
    let request = publisher.request().sweep_leftovers();
    whole(fx.index_with(2, Some(request)).1);
    assert_eq!(fx.staging().unwrap().len(), 2);
    drop(held);
    whole(fx.update(2, &publisher, &old[..1]));
    assert_eq!(fx.staging(), None);
    assert_eq!(fx.labels(), [true, false, false]);
}

#[test]
fn a_sweep_spares_what_this_process_staged_and_what_the_request_asks_for() {
    let fx = Fx::new();
    let old = fx.staged(&start(&fx.dir), &[0, 1, 2]);
    // The first is staged again under the name of the one that was left, and
    // links fail, so that what is asked for stays where it is.
    let (publisher, _) = Publisher::start_linking_with_for_test(&fx.dir, no_links_later);
    let mine = fx.stage(&publisher, 0);
    assert_eq!(mine.name, old[0].name);
    let request = ask(&publisher, &old[1..2]).sweep_leftovers();
    let (events, repair) = told(fx.index_with(3, Some(request)).1);
    assert_eq!((events.len(), repair), (1, Some(vec![])));
    let both = sorted(vec![name(&mine), name(&old[1])]);
    assert_eq!(fx.staging(), Some(both.clone()));
    // The one that was asked for is no leftover any more.
    let sweep = || Some(publisher.request().sweep_leftovers());
    whole(fx.update_with(3, sweep()).1);
    assert_eq!(fx.staging(), Some(both));

    // One that is asked for as that of something else is spared, and is left
    // over still.
    let publisher = start(&fx.dir);
    let request = publisher.request().again(&old[1].expected, &stored(9));
    let (_, repair) = told(fx.update_with(3, Some(request.sweep_leftovers())).1);
    assert_eq!(repair, Some(vec![0]));
    assert_eq!(fx.staging(), Some(vec![name(&old[1])]));
    whole(
        fx.update_with(3, Some(publisher.request().sweep_leftovers()))
            .1,
    );
    assert_eq!(fx.staging(), None);
}

#[test]
fn no_sweep_removes_nothing() {
    let fx = Fx::new();
    fx.staged(&start(&fx.dir), &[0, 1]);
    let all = fx.staging();
    let publisher = start(&fx.dir);
    let third = fx.staged(&publisher, &[2]);
    whole(fx.index(3, &publisher, &third));
    assert_eq!(fx.staging(), all);
    whole(fx.update(3, &publisher, &[]));
    whole(fx.compact(3, &publisher, &[]));
    whole(fx.update_with(2, None).1);
    assert_eq!(fx.staging(), all);
}

/// From the base, from the overlay that is replaced, and from what is staged
/// still when the segment has lost its file. Nothing is prepared or written.
#[test]
fn rows_carry_over_a_restart_when_the_store_is_unchanged() {
    let fx = Fx::new();
    let old = start(&fx.dir);
    let mut staged = fx.staged(&old, &[0]);
    whole(fx.index(1, &old, &staged));
    staged.extend(fx.staged(&old, &[1]));
    whole(fx.update(2, &old, &staged));
    drop(old);

    let written = bytes_written_for_test();
    let same = [0, 1].map(|n| (n, stored(n)));
    let publisher = start(&fx.dir);
    for (n, had) in staged.iter().enumerate() {
        assert!(fx.recorded(n).unwrap() == *had.expected);
    }
    assert!(fx.recorded(2).is_none());
    let request = carried(&fx, &publisher, &same).sweep_leftovers();
    whole(fx.update_with(3, Some(request)).1);
    assert_eq!(fx.labels(), [true, true, false]);
    let publisher = start(&fx.dir);
    let request = carried(&fx, &publisher, &same);
    whole(fx.compact_with(3, Some(request)).1);
    assert_eq!(fx.labels(), [true, true, false]);
    assert_eq!(bytes_written_for_test(), written);

    // Staged twice by a process that ended: one good, and one bad.
    fx.staged(&start(&fx.dir), &[0, 1]);
    let staging = fx.dir.join(STAGING_DIR);
    flip(&staging.join(name(&staged[1])));
    for had in &staged {
        fs::remove_file(fx.base().join(name(had))).unwrap();
    }
    let publisher = start(&fx.dir);
    let request = carried(&fx, &publisher, &same).sweep_leftovers();
    let (events, repair) = told(fx.update_with(3, Some(request)).1);
    assert_eq!((events.len(), repair), (1, Some(vec![1])));
    assert_eq!(events[0].kind, LogKind::LeftOut);
    assert_eq!(fx.labels(), [true, false, false]);
}

/// A changed manifest, a changed or added index and another root are each
/// something else. A withdrawn commit has no `now`, so it is not asked for.
#[test]
fn a_row_does_not_carry_over_when_the_store_changed_or_withdrew() {
    let made = |manifest: u8, indexes: &[(u8, &'static str)]| {
        Produced::new([manifest; 32], indexes.iter().map(|(n, r)| ([*n; 32], *r)))
    };
    let was = || made(1, &[(5, "a"), (6, "")]);
    let changed = [
        made(2, &[(5, "a"), (6, "")]),
        made(1, &[(5, "a"), (7, "")]),
        made(1, &[(5, "b"), (6, "")]),
        made(1, &[(5, "a")]),
        made(1, &[(5, "a"), (6, ""), (7, "")]),
        Produced::default(),
    ];
    let fx = Fx::new();
    let old = start(&fx.dir);
    let staged = old.stage(&fx.prepared(1), was()).unwrap();
    let request = ask(&old, &fx.staged(&old, &[0])).staged(staged, &was());
    whole(fx.index_with(2, Some(request)).1);
    drop(old);
    for now in changed {
        let publisher = start(&fx.dir);
        let request = carried(&fx, &publisher, &[(0, stored(0)), (1, now)]);
        let (events, repair) = told(fx.update_with(2, Some(request)).1);
        assert_eq!((events.len(), repair), (1, Some(vec![1])));
        assert_eq!(events[0].kind, LogKind::LeftOut);
        assert_eq!(fx.labels(), [true, false, false]);
        assert!(fx.recorded(1).is_none());
        // The base has the row, and nothing else is needed to have it back.
        let publisher = start(&fx.dir);
        let staged = publisher.stage(&fx.prepared(1), was()).unwrap();
        let request = carried(&fx, &publisher, &[(0, stored(0))]);
        whole(fx.update_with(2, Some(request.staged(staged, &was()))).1);
        assert_eq!(fx.labels(), [true, true, false]);
    }
    let publisher = start(&fx.dir);
    let request = carried(&fx, &publisher, &[(0, stored(0))]);
    whole(fx.update_with(2, Some(request)).1);
    assert_eq!(fx.labels(), [true, false, false]);
    assert!(fx.recorded(1).is_none());
}

fn flip(path: &Path) {
    let mut b = fs::read(path).unwrap();
    *b.last_mut().unwrap() ^= 1;
    fs::write(path, b).unwrap();
}

thread_local! {
    static HARM: Cell<bool> = const { Cell::new(false) };
}

/// Links work, and if told to the file is then changed in place, with the time
/// of its last write put back.
fn harmed_when_linked(from: &Path, to: &Path) -> io::Result<()> {
    fs::hard_link(from, to)?;
    if !is_probe(to) && HARM.get() {
        let was = fs::metadata(to)?.modified()?;
        flip(to);
        fs::File::options()
            .write(true)
            .open(to)?
            .set_modified(was)?;
    }
    Ok(())
}

/// A table finds what the publisher cannot see by the file's stamp.
#[test]
fn a_forgotten_file_is_verified_before_it_is_named_again() {
    let fx = Fx::new();
    let (publisher, _) = Publisher::start_linking_with_for_test(&fx.dir, harmed_when_linked);
    let mut staged = fx.staged(&publisher, &[0]);
    whole(fx.index(1, &publisher, &staged));
    staged.extend(fx.staged(&publisher, &[1]));
    HARM.set(true);
    whole(fx.update(2, &publisher, &staged));
    HARM.set(false);
    let found_bad = || {
        let Opened::On(table) = fx.table() else {
            panic!("it is off")
        };
        let tree = tree();
        let (commit, event) = table.commit(View::new(REPO, &fx.commits[1].0, &tree.listing));
        assert!(commit.is_none() && !table.is_on());
        event.unwrap().for_log()
    };
    // It is named again as long as the publisher takes it for good.
    found_bad();
    whole(fx.update(2, &publisher, &staged));
    let event = found_bad();
    assert_eq!(event.kind, LogKind::File);

    publisher.forget(event.file().unwrap());
    let (events, repair) = told(fx.update(2, &publisher, &staged));
    assert_eq!((events.len(), repair), (1, Some(vec![1])));
    assert_eq!(fx.labels(), [true, false, false]);
    staged[1] = fx.stage(&publisher, 1);
    whole(fx.update(2, &publisher, &staged));
    assert_eq!(fx.labels(), [true, true, false]);
}

/// The publisher forgets by itself what its own verification finds bad: the
/// good copy elsewhere is read again before it is named.
#[test]
fn a_file_that_a_publish_finds_bad_is_forgotten() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let mut staged = fx.staged(&publisher, &[0]);
    whole(fx.index(1, &publisher, &staged));
    // The base's goes bad, and a good one is in the overlay.
    let path = fx.base().join(name(&staged[0]));
    fs::remove_file(&path).unwrap();
    staged[0] = fx.stage(&publisher, 0);
    whole(fx.update(2, &publisher, &staged));
    let read = |n: usize| {
        let before = files_read_for_test();
        whole(fx.update(n, &publisher, &staged));
        files_read_for_test() - before
    };
    // Gone is not bad.
    assert_eq!(read(3), 0);
    fs::copy(fx.serving().join(name(&staged[0])), &path).unwrap();
    flip(&path);
    // The bad one and the good one.
    assert_eq!(read(2), 2);
    assert_eq!(fx.labels(), [true, false, false]);
}

/// The base's file, the one of the overlay that goes and the staged one: a
/// repair finds the first and the last. In a compaction the base goes as well.
/// When the base is to serve alone nothing is put into any segment.
#[test]
fn a_publish_that_could_not_try_links_says_which_files_are_lost() {
    for (verb, lost) in [
        ("update", vec![1]),
        ("base", vec![1]),
        ("compact", vec![0, 1]),
    ] {
        let fx = Fx::new();
        let good = start(&fx.dir);
        if verb == "base" {
            // One without a table: it can serve alone while nothing has one.
            whole(fx.index(3, &good, &[]));
        } else {
            whole(fx.index(1, &good, &fx.staged(&good, &[0])));
        }
        let mut staged = fx.staged(&good, &[0, 1]);
        whole(fx.update(2, &good, &staged));
        // In the base case the first is staged once more.
        if verb == "base" {
            fx.stage(&good, 0);
        }
        staged.extend(fx.staged(&good, &[2]));
        if verb != "base" {
            let request = ask(&good, &staged[..2]).give_up(&staged[0].expected);
            whole(fx.update_with(2, Some(request)).1);
        }

        let held = fs::File::open(fx.dir.join(STAGING_DIR)).unwrap();
        held.lock().unwrap();
        let (unknown, event) = Publisher::start_at_once_for_test(&fx.dir, fs_link);
        assert!(event.is_some());
        let published = match verb {
            "compact" => fx.compact(2, &unknown, &staged),
            _ => fx.update(3, &unknown, &staged),
        };
        let (events, repair) = told(published);
        assert_eq!(events[0].kind, LogKind::ScipNotWritten, "{verb}");
        assert_eq!(repair, Some(lost.clone()), "{verb}");
        assert_eq!(fx.off(), LogKind::NoTable, "{verb}");
        drop(held);

        // It is as it said, and enough.
        let (_, repair) = told(fx.update(3, &unknown, &staged));
        assert_eq!(repair, Some(lost.clone()), "{verb}");
        for n in lost {
            staged[n] = fx.stage(&unknown, n);
        }
        whole(fx.update(3, &unknown, &staged));
        assert_eq!(fx.labels(), [true; 3], "{verb}");
    }
}

/// Also one that is of something else by now.
#[test]
fn a_publish_that_could_not_try_links_says_which_files_are_outdated() {
    let fx = Fx::new();
    let staged = fx.staged(&start(&fx.dir), &[0, 1]);
    let held = fs::File::open(fx.dir.join(STAGING_DIR)).unwrap();
    held.lock().unwrap();
    let (unknown, _) = Publisher::start_at_once_for_test(&fx.dir, fs_link);
    let request = unknown.request().again(&staged[0].expected, &stored(9));
    let request = request.again(&staged[1].expected, &staged[1].now);
    let (_, repair) = told(fx.index_with(2, Some(request)).1);
    assert_eq!(repair, Some(vec![0]));
}

/// They hold what is asked for and staged, of commits that not everyone may
/// see.
#[test]
fn the_debug_text_of_a_request_does_not_depend_on_its_commits() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0, 1]);
    let text = |n: usize| {
        let request = ask(&publisher, &staged[n..=n]).give_up(&staged[n].expected);
        format!("{request:?} {request:#?}")
    };
    assert_eq!(text(0), text(1));
    let none = publisher.request();
    assert_eq!(format!("{none:?} {none:#?}"), text(0));
    assert_eq!(format!("{none:?}"), "Request { links: On, .. }");
    let before = format!("{publisher:?}");
    whole(fx.index(2, &publisher, &staged));
    assert_eq!(format!("{publisher:?}"), before);
    assert_eq!(before, "Publisher { links: On, .. }");
}

// ------------------------------------------------------- updates in between

impl Fx {
    /// Commit `n`, as whoever decides what is eligible names it.
    fn eligible(&self, n: usize) -> Eligible {
        Eligible {
            repo: REPO.into(),
            commit: self.commits[n].0.clone(),
            listing: *tree().listing.identity(),
            ref_name: "refs/heads/main".into(),
        }
    }
}

/// What is published after `CURRENT` was replaced is published, whatever fails
/// then: the request before it could bring back what it withdrew.
#[test]
fn a_publish_that_fails_after_current_was_replaced_refuses_older_requests() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0, 1]);
    whole(fx.index(2, &publisher, &[]));
    whole(fx.update(2, &publisher, &staged));
    let older = ask(&publisher, &staged);
    // The overlay that is replaced cannot be collected: a directory has the
    // place of its lock.
    let overlay = fx.serving();
    let overlay = overlay.file_name().unwrap().to_str().unwrap();
    let lock = fx.dir.join("pins").join(format!("{overlay}.lock"));
    let _ = fs::remove_file(&lock);
    fs::create_dir_all(&lock).unwrap();
    let before = read_record(&fx.dir).unwrap().unwrap().generation;
    let (m, opts) = (fx.manifest(2), BuildOpts::default());
    let newer = Some(ask(&publisher, &staged[1..]));
    let made = update_with_scip(&fx.dir, &m, &SkipRules::LEGACY_D2, &opts, None, newer);
    assert!(made.is_err());
    assert!(read_record(&fx.dir).unwrap().unwrap().generation > before);
    assert_eq!(fx.labels(), [false, true, false]);
    fs::remove_dir(&lock).unwrap();

    let (events, repair) = told(fx.update_with(2, Some(older)).1);
    assert_eq!((events.len(), repair), (1, None));
    assert_eq!(events[0].kind, LogKind::LeftOut);
    assert_eq!(fx.labels(), [false, true, false]);
}

/// And one that fails before it does not count.
#[test]
fn a_publish_that_fails_before_current_is_replaced_refuses_nothing() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0, 1]);
    whole(fx.index(2, &publisher, &staged[..1]));
    let older = ask(&publisher, &staged);
    // The manifest's copy cannot be written.
    let copies = fx.dir.join("manifests");
    let away = fx.root.join("away");
    fs::rename(&copies, &away).unwrap();
    fs::write(&copies, b"").unwrap();
    let (m, opts) = (fx.manifest(2), BuildOpts::default());
    let newer = Some(ask(&publisher, &staged[1..]));
    let made = update_with_scip(&fx.dir, &m, &SkipRules::LEGACY_D2, &opts, None, newer);
    assert!(made.is_err());
    fs::remove_file(&copies).unwrap();
    fs::rename(&away, &copies).unwrap();
    whole(fx.update_with(2, Some(older)).1);
    assert_eq!(fx.labels(), [true, true, false]);
}

/// By this process, by one that has just started, and by each way to write a
/// segment. Nothing that is staged is touched, and a request that waits is not
/// refused after it.
#[test]
fn an_update_for_another_reason_carries_the_rows_over() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0, 1]);
    whole(fx.index(3, &publisher, &staged));
    let third = fx.stage(&publisher, 2);
    let waits = ask(&publisher, &[staged.clone(), vec![third]].concat());
    whole(fx.update_with(2, Some(publisher.carry_over())).1);
    assert_eq!(fx.labels(), [true, true, false]);
    whole(fx.compact_with(2, Some(publisher.carry_over())).1);
    assert_eq!(fx.labels(), [true, true, false]);
    assert_eq!(fx.staging().map(|s| s.len()), Some(1));
    whole(fx.update_with(3, Some(waits)).1);
    assert_eq!(fx.labels(), [true; 3]);

    let publisher = start(&fx.dir);
    let gone = [fx.eligible(0)];
    whole(fx.update_with(3, Some(publisher.carry_over())).1);
    assert_eq!(fx.labels(), [true; 3]);
    whole(
        fx.update_with(3, Some(publisher.carry_over().without(&gone)))
            .1,
    );
    assert_eq!(fx.labels(), [false, true, true]);
    // It stays gone.
    whole(fx.compact_with(3, Some(publisher.carry_over())).1);
    assert_eq!(fx.labels(), [false, true, true]);
    // Without a table there is nothing to carry over, and nothing is wrong.
    whole(fx.update_with(3, None).1);
    whole(fx.update_with(3, Some(start(&fx.dir).carry_over())).1);
    assert_eq!(fx.labels(), [false; 3]);
}

/// Precise data is off then, and a repair is asked for. A process that has
/// published before knows the rows itself.
#[test]
fn an_unreadable_table_does_not_fail_an_update() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0]);
    let spoil = || {
        let table = fx.serving().join(TABLE_FILE);
        let _ = fs::remove_file(&table);
        symlink(&table, &table).unwrap();
    };
    whole(fx.index(1, &publisher, &staged));
    spoil();
    whole(fx.update_with(2, Some(publisher.carry_over())).1);
    assert_eq!(fx.labels(), [true, false, false]);
    spoil();
    let (events, repair) = told(fx.update_with(1, Some(start(&fx.dir).carry_over())).1);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, LogKind::ScipNotWritten);
    assert_eq!(repair, Some(vec![]));
    assert_eq!(fx.labels(), [false; 3]);
}

/// Each publish writes a generation, so what changes nothing is not to be
/// published; and what takes a row away is not to wait.
#[test]
fn a_request_says_what_it_would_change() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0, 1]);
    assert_eq!(ask(&publisher, &staged).wants(), Wants::Rows);
    assert_eq!(ask(&publisher, &[]).wants(), Wants::Nothing);
    whole(fx.index(3, &publisher, &staged));
    assert_eq!(ask(&publisher, &staged).wants(), Wants::Nothing);
    assert_eq!(ask(&publisher, &staged[1..]).wants(), Wants::Removal);
    let gone = [fx.eligible(0)];
    assert_eq!(
        ask(&publisher, &staged).without(&gone).wants(),
        Wants::Removal
    );
    let third = fx.stage(&publisher, 2);
    let all = [staged.clone(), vec![third.clone()]].concat();
    assert_eq!(ask(&publisher, &all).wants(), Wants::Rows);
    // One is added and one goes.
    assert_eq!(ask(&publisher, &all[1..]).wants(), Wants::Removal);
    // Without what it adds: that takes a row away, or is nothing.
    let left = |all| {
        let mut request = ask(&publisher, all);
        assert!(request.leave_out_additions());
        request.wants()
    };
    assert_eq!(left(&all[1..]), Wants::Removal);
    assert_eq!(left(&all), Wants::Nothing);
    assert_eq!(left(&staged[1..]), Wants::Removal);
    let given_up = ask(&publisher, &staged).give_up(&third.expected);
    assert_eq!(given_up.wants(), Wants::Cleanup);

    let after = start(&fx.dir);
    assert_eq!(ask(&after, &staged).wants(), Wants::Nothing);
    let sweeps = ask(&after, &staged).sweep_leftovers();
    assert_eq!(sweeps.wants(), Wants::Cleanup);
    // Without links no row could be added.
    let (off, _) = Publisher::start_linking_with_for_test(&fx.dir, no_links);
    assert_eq!(ask(&off, &all).wants(), Wants::Nothing);
    assert_eq!(ask(&off, &all[1..]).wants(), Wants::Removal);
}

/// Its last step before `CURRENT` cannot be done. Nothing names the overlay that
/// it wrote, which is gone at once: on a full volume there may be no next writer
/// to remove it.
#[test]
fn a_failed_update_leaves_no_overlay() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let staged = fx.staged(&publisher, &[0]);
    whole(fx.index(1, &publisher, &staged));
    whole(fx.update(2, &publisher, &staged));
    let segments = || {
        let found = fs::read_dir(fx.dir.join("segments")).unwrap();
        sorted(found.map(|e| e.unwrap().file_name()).collect())
    };
    let before = segments();
    assert_eq!(before.len(), 1);
    let (copies, moved) = (fx.dir.join("manifests"), fx.dir.join("moved"));
    let (from, to, nowhere) = (copies.clone(), moved.clone(), fx.dir.join("nowhere"));
    at_begin_for_test(move || {
        fs::rename(&from, &to).unwrap();
        // Nothing is there, and no directory can be made there.
        std::os::unix::fs::symlink(&nowhere, &from).unwrap();
    });
    let (m, opts) = (fx.manifest(1), BuildOpts::default());
    let rules = &SkipRules::LEGACY_D2;
    let request = Some(ask(&publisher, &[]));
    let made = update_with_scip(&fx.dir, &m, rules, &opts, fx.nav.as_ref(), request);
    let why = format!("{:#}", made.unwrap_err());
    assert!(
        why.contains("creating") && why.contains("manifests"),
        "{why}"
    );
    assert_eq!(segments(), before);

    fs::remove_file(&copies).unwrap();
    fs::rename(&moved, &copies).unwrap();
    assert_eq!(fx.labels(), [true, false, false]);
    whole(fx.update(2, &publisher, &staged));
    assert_eq!(fx.labels(), [true, false, false]);
}

/// Where letter case does not count, a rename onto the lowercase name would
/// replace the file that is listed under the other. That is not ours, so nothing
/// is staged, there or anywhere. Only the uppercase entry is made here.
#[test]
fn staging_does_not_replace_a_name_of_another_letter_case() {
    let fx = Fx::new();
    let publisher = start(&fx.dir);
    let ours = fx.stage(&publisher, 0).name;
    let hex = ours.strip_suffix(".lfprep").unwrap();
    let theirs = format!("{}.lfprep", hex.to_uppercase());
    assert_ne!(theirs, ours);
    let staging = fx.dir.join(STAGING_DIR);
    fs::remove_file(staging.join(&ours)).unwrap();
    fs::write(staging.join(&theirs), b"theirs").unwrap();
    let made = publisher.stage(&fx.prepared(0), stored(0));
    assert!(made.is_err());
    assert_eq!(fx.staging(), Some(vec![theirs.clone()]));
    assert_eq!(fs::read(staging.join(&theirs)).unwrap(), b"theirs");
    // Another commit's file has another name.
    let other = fx.stage(&publisher, 1).name;
    assert_eq!(fx.staging(), Some(sorted(vec![theirs, other])));
}
