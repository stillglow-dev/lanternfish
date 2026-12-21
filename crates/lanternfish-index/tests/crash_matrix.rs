//! Part 2 of lane index-robust: the publish path, crashed at every durable
//! step boundary, for every writer.
//!
//! For each writer verb (`update`, `compact`, `index` over an existing
//! generation, which builds a new base segment, and the first in-place
//! `index` of a fresh directory), with nav on and off, and with a reader
//! pin on the served generation held or not, the `lanternfish` CLI is
//! SIGKILLed at each of its fault points ([`TEST_CRASH_AT_ENV`]), one point
//! per run, from an identical pre-state. After every kill the directory is
//! reopened as a fresh process would and must serve exactly the old
//! generation (kill before the `CURRENT` rename) or exactly the new one
//! (after it): the generation number, the manifest fingerprint, every
//! segment's CRCs, the occurrence multiset and the answers of a query
//! sample equal a fresh build of that manifest, every answer is complete,
//! and nav is available exactly when it is for that generation. A held
//! pin keeps its segments byte-identical. Then a second crash: the
//! recovery run (the same verb again) is itself killed at each of its
//! points (nav on and off), with the same checks; and finally clean runs must succeed and
//! leave no orphan once the pin is released.
//!
//! The kill is SIGKILL (no destructors, no unwinding), so what is tested is
//! the order of namespace changes (create, rename, unlink) and the
//! recovery from any prefix of them. It does not simulate power loss:
//! an unsynced write survives a process kill, and on macOS `fsync` is not
//! `F_FULLFSYNC`.

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::{exhaustive, query, ref_at, repo_entry, synth_repo};
use lanternfish_core::{Engine, HitKey, Manifest, Query};
use lanternfish_index::locks::read_current_pinned;
use lanternfish_index::nav::{NavBuild, NavView};
use lanternfish_index::snapshot::{
    CURRENT_FILE, MANIFESTS_DIR, OVERLAY_FILE, SEGMENTS_DIR, SnapshotRecord, read_record,
};
use lanternfish_index::update::{TEST_COUNT_FAULTS_ENV, TEST_CRASH_AT_ENV, TEST_ENOSPC_AT_ENV};
use lanternfish_index::{Index, SpikeEngine, manifest_fingerprint};

type Answers = Vec<Vec<(HitKey, Option<String>)>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verb {
    /// `update` to B from a generation with an overlay (A, then C).
    Update,
    /// `compact` of B from a generation with an overlay (A, then B).
    Compact,
    /// `index` of B over a generation with an overlay (A, then C): a new
    /// base segment.
    Rebuild,
    /// `index` of B into a fresh directory: in place.
    First,
}

impl Verb {
    fn cli(self) -> &'static str {
        match self {
            Verb::Update => "update",
            Verb::Compact => "compact",
            Verb::Rebuild | Verb::First => "index",
        }
    }
}

/// A manifest and what a fresh build of it answers.
struct Want {
    fp: String,
    occurrences: Vec<(String, String, String, String)>,
    answers: Answers,
}

struct Fx {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    a: Manifest,
    b: Manifest,
    c: Manifest,
    pb: PathBuf,
    qs: Vec<Query>,
    want: BTreeMap<String, Want>,
}

fn fixture() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_owned();
    let synth = synth_repo(&root.join("synth.git"), 17, 300, 3, 80, 2);
    let c = |i: usize| &synth.commits[i];
    let last = *synth.main.last().unwrap();
    let mk = |refs: Vec<(&str, usize)>, two: Option<usize>| {
        let mut repos = vec![repo_entry(
            "synth/one",
            &synth.dir,
            refs.into_iter().map(|(n, i)| ref_at(n, c(i))).collect(),
        )];
        if let Some(i) = two {
            repos.push(repo_entry(
                "synth/two",
                &synth.dir,
                vec![ref_at("refs/heads/main", c(i))],
            ));
        }
        let mut m = Manifest {
            format_version: 1,
            tier: "matrix".into(),
            repos,
        };
        m.sort();
        m.validate().unwrap();
        m
    };
    let a = mk(vec![("refs/heads/main", synth.main[0])], None);
    let cm = mk(
        vec![
            ("refs/heads/main", synth.main[1]),
            ("refs/heads/side", last + 1),
        ],
        None,
    );
    let b = mk(
        vec![("refs/heads/main", last), ("refs/heads/new", last + 2)],
        Some(synth.main[2]),
    );
    let pb = root.join("b.json");
    b.save(&pb).unwrap();
    let qs: Vec<Query> = [
        ("TOKEN_7", false, true),
        ("^line (alpha|beta) ", true, true),
        ("token_1[0-9]", true, false),
    ]
    .iter()
    .enumerate()
    .map(|(i, (p, re, cs))| query(&format!("M{i}"), p, *re, *cs, None))
    .collect();
    let mut want = BTreeMap::new();
    for (name, m) in [("a", &a), ("b", &b), ("c", &cm)] {
        let dir = root.join(format!("fresh-{name}"));
        std::fs::create_dir_all(&dir).unwrap();
        let mut e = SpikeEngine::legacy_d2();
        e.index(m, &dir).unwrap();
        want.insert(
            manifest_fingerprint(m),
            Want {
                fp: manifest_fingerprint(m),
                occurrences: e.snapshot().unwrap().occurrences().unwrap(),
                answers: qs.iter().map(|q| exhaustive(&e, q)).collect(),
            },
        );
    }
    Fx {
        _tmp: tmp,
        root,
        a,
        b,
        c: cm,
        pb,
        qs,
        want,
    }
}

fn engine(nav: bool) -> SpikeEngine {
    if nav {
        SpikeEngine::legacy_d2().with_nav(NavBuild::in_process())
    } else {
        SpikeEngine::legacy_d2()
    }
}

fn cli(verb: Verb, fx: &Fx, dir: &Path, nav: bool) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_lanternfish"));
    c.args([verb.cli(), "--manifest"])
        .arg(&fx.pb)
        .arg("--index-dir")
        .arg(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if nav {
        c.args(["--nav", "--nav-in-process"]);
    }
    if matches!(verb, Verb::Rebuild | Verb::First) {
        // The in-process engines here build under LEGACY_D2; the CLI's
        // `index` default is the daemon's 2 MiB (D42). `update` and
        // `compact` keep the index's recorded rules.
        c.args(["--max-content-bytes", "1048576"]);
    }
    c
}

/// The pre-state of `verb` in a fresh `dir`; `None` for `First` (an empty
/// directory).
fn pre_state(fx: &Fx, verb: Verb, dir: &Path, nav: bool) -> Option<SnapshotRecord> {
    std::fs::create_dir_all(dir).unwrap();
    let mut e = engine(nav);
    match verb {
        Verb::First => return None,
        Verb::Update | Verb::Rebuild => {
            e.index(&fx.a, dir).unwrap();
            e.update(&fx.c, dir).unwrap();
        }
        Verb::Compact => {
            e.index(&fx.a, dir).unwrap();
            e.update(&fx.b, dir).unwrap();
        }
    }
    Some(read_record(dir).unwrap().unwrap())
}

/// The points of one unkilled run: `(n, name)` in order.
fn fault_points(out: &std::process::Output, prefix: &str) -> Vec<String> {
    let points: Vec<(usize, String)> = String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter_map(|l| {
            let mut it = l.strip_prefix(prefix)?.splitn(2, ' ');
            Some((it.next()?.parse().ok()?, it.next()?.to_owned()))
        })
        .collect();
    assert!(
        points.iter().enumerate().all(|(i, (n, _))| i == *n),
        "points not numbered 0..N: {points:?}"
    );
    points.into_iter().map(|(_, p)| p).collect()
}

/// Digest of a pinned generation's files, read from its record.
fn digest(dir: &Path, rec: &SnapshotRecord) -> blake3::Hash {
    let mut h = blake3::Hasher::new();
    let base = Index::open(
        &dir.join(&rec.base.dir),
        Some(&rec.base.manifest_fingerprint),
    )
    .unwrap();
    base.verify_content().unwrap();
    for d in 0..base.n_docs() {
        h.update(base.content(d).unwrap());
    }
    h.update(
        &std::fs::read(
            dir.join(&rec.base.dir)
                .join(lanternfish_index::format::INDEX_FILE),
        )
        .unwrap(),
    );
    if let Some(o) = &rec.overlay {
        h.update(&std::fs::read(dir.join(&o.dir).join(OVERLAY_FILE)).unwrap());
        if o.docs > 0 {
            let ov = Index::open(&dir.join(&o.dir), Some(&rec.manifest_fingerprint)).unwrap();
            ov.verify_content().unwrap();
            for d in 0..ov.n_docs() {
                h.update(ov.content(d).unwrap());
            }
        }
    }
    h.finalize()
}

/// Orphans: `CURRENT.tmp`, unnamed segments, trash, unnamed manifest
/// copies, `.tmp` files of the in-place base.
fn orphans(dir: &Path) -> Vec<String> {
    let rec = read_record(dir).unwrap().unwrap();
    let mut out = Vec::new();
    if dir.join(format!("{CURRENT_FILE}.tmp")).exists() {
        out.push("CURRENT.tmp".to_owned());
    }
    if let Ok(rd) = std::fs::read_dir(dir.join(SEGMENTS_DIR)) {
        for e in rd {
            let name = format!(
                "{SEGMENTS_DIR}/{}",
                e.unwrap().file_name().to_string_lossy()
            );
            if name != rec.base.dir && rec.overlay.as_ref().is_none_or(|o| o.dir != name) {
                out.push(name);
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(dir.join(MANIFESTS_DIR)) {
        for e in rd {
            let name = format!(
                "{MANIFESTS_DIR}/{}",
                e.unwrap().file_name().to_string_lossy()
            );
            if rec.manifest.as_ref().is_none_or(|m| m.path != name) {
                out.push(name);
            }
        }
    }
    for e in std::fs::read_dir(dir).unwrap() {
        let n = e.unwrap().file_name().to_string_lossy().into_owned();
        if n.ends_with(".tmp") {
            out.push(n);
        }
    }
    out
}

/// After a kill: the directory serves exactly generation `gen` answering
/// for `fp` (or, with `None`, has no generation at all), correctly and
/// completely, with nav as `nav_avail` says.
fn check_serves(fx: &Fx, dir: &Path, want: Option<(u64, &str, bool)>, what: &str) {
    let Some((generation, fp, nav_avail)) = want else {
        assert!(
            read_record(dir).unwrap().is_none(),
            "{what}: a generation was published"
        );
        assert!(
            lanternfish_index::generation::Generation::open_current(
                dir,
                &lanternfish_index::generation::SegmentCache::new()
            )
            .is_err(),
            "{what}: a pinned open without CURRENT must fail"
        );
        return;
    };
    // As a server does (pinned) and as an operator's tool does.
    let s = lanternfish_index::Snapshot::open_pinned(dir)
        .unwrap_or_else(|e| panic!("{what}: open failed: {e:#}"));
    assert_eq!(s.generation(), generation, "{what}: generation");
    assert_eq!(s.manifest_fingerprint(), fp, "{what}: fingerprint");
    s.verify_content().unwrap();
    let w = &fx.want[fp];
    assert_eq!(w.fp, fp);
    assert_eq!(
        s.occurrences().unwrap(),
        w.occurrences,
        "{what}: occurrences"
    );
    let mut e = SpikeEngine::legacy_d2();
    e.open_current(dir).unwrap();
    for (q, ans) in fx.qs.iter().zip(&w.answers) {
        assert_eq!(&exhaustive(&e, q), ans, "{what}: {}", q.id);
    }
    let scheme = NavBuild::in_process().scheme();
    assert_eq!(
        NavView::open(s.as_generation(), scheme)
            .unwrap()
            .available(),
        nav_avail,
        "{what}: nav availability"
    );
}

/// What a case's runs leave: the generation before (None for `First`) and
/// after, with nav availability.
struct Ends {
    old: Option<(u64, String, bool)>,
    new: (u64, String, bool),
    points: Vec<String>,
    publish_at: usize,
}

fn nav_available(dir: &Path) -> bool {
    let s = lanternfish_index::Snapshot::open(dir, None).unwrap();
    NavView::open(s.as_generation(), NavBuild::in_process().scheme())
        .unwrap()
        .available()
}

/// One unkilled run from the pre-state (with the reader pin held when
/// `pin`, as the killed runs will: a pinned GC passes fewer points).
fn learn(fx: &Fx, verb: Verb, nav: bool, pin: bool, dir: &Path) -> Ends {
    let pre = pre_state(fx, verb, dir, nav);
    let _held =
        (pin && pre.is_some()).then(|| read_current_pinned(dir, |_, _| None).unwrap().unwrap());
    let old = pre.as_ref().map(|r| {
        (
            r.generation,
            r.manifest_fingerprint.clone(),
            nav_available(dir),
        )
    });
    let out = cli(verb, fx, dir, nav)
        .env(TEST_COUNT_FAULTS_ENV, "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{verb:?}: unkilled run failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let points = fault_points(&out, "FAULT ");
    let publish_at = points
        .iter()
        .position(|n| n == "after_publish")
        .expect("an after_publish point");
    assert_eq!(points[publish_at - 1], "publish_tmp_written", "{points:?}");
    let rec = read_record(dir).unwrap().unwrap();
    let new = (rec.generation, rec.manifest_fingerprint, nav_available(dir));
    assert_eq!(new.1, manifest_fingerprint(&fx.b));
    Ends {
        old,
        new,
        points,
        publish_at,
    }
}

fn kill_at(fx: &Fx, verb: Verb, nav: bool, dir: &Path, k: usize, what: &str) {
    use std::os::unix::process::ExitStatusExt;
    let out = cli(verb, fx, dir, nav)
        .env(TEST_CRASH_AT_ENV, k.to_string())
        .output()
        .unwrap();
    assert_eq!(
        out.status.signal(),
        Some(9),
        "{what}: the run must die from SIGKILL there ({:?}): {}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
}

/// One part of a case's kill points: those `k` with `k % of == at`. A case
/// is split into parts so that nextest runs them in parallel; the parts of
/// a case together kill at every point.
#[derive(Debug, Clone, Copy)]
struct Part {
    at: usize,
    of: usize,
}

/// True when `v` holds each of `0..v.len()` exactly once: a split names
/// every part once.
const fn is_permutation(v: &[usize]) -> bool {
    let mut i = 0;
    while i < v.len() {
        if v[i] >= v.len() {
            return false;
        }
        let mut j = i + 1;
        while j < v.len() {
            if v[i] == v[j] {
                return false;
            }
            j += 1;
        }
        i += 1;
    }
    true
}

/// One `#[test]` per part of `$f`'s case, `$f(Part { at, of })`; the
/// parts listed must be exactly `0..of`, checked at compile time, so no
/// kill point is left without its test.
macro_rules! parts {
    ($f:ident, $of:literal; $($name:ident = $at:literal),+ $(,)?) => {
        const _: () = assert!(
            [$($at),+].len() == $of && is_permutation(&[$($at),+]),
            "every part needs exactly one test"
        );
        $(
            #[test]
            fn $name() {
                $f(Part { at: $at, of: $of });
            }
        )+
    };
}

/// The whole matrix of one (verb, nav, pin) case; returns the points.
fn case(fx: &Fx, verb: Verb, nav: bool, pin: bool, second_crash: bool) -> Vec<String> {
    case_part(fx, verb, nav, pin, second_crash, Part { at: 0, of: 1 })
}

/// The kill points of `part` of one (verb, nav, pin) case; returns all the
/// points the unkilled run passed (every part learns them the same way).
fn case_part(
    fx: &Fx,
    verb: Verb,
    nav: bool,
    pin: bool,
    second_crash: bool,
    part: Part,
) -> Vec<String> {
    let base = fx.root.join(format!("{verb:?}-nav{nav}-pin{pin}"));
    let ends = learn(fx, verb, nav, pin, &base.join("learn"));
    let n = ends.points.len();
    assert!(part.at < part.of);
    let at = |k: usize| -> Option<(u64, &str, bool)> {
        if k < ends.publish_at {
            ends.old.as_ref().map(|(g, f, a)| (*g, f.as_str(), *a))
        } else {
            Some((ends.new.0, ends.new.1.as_str(), ends.new.2))
        }
    };
    for k in (part.at..n).step_by(part.of) {
        let name = &ends.points[k];
        let dir = base.join(format!("k{k}"));
        pre_state(fx, verb, &dir, nav);
        let held = pin.then(|| {
            let (rec, pins) = read_current_pinned(&dir, |_, _| None).unwrap().unwrap();
            let d = digest(&dir, &rec);
            (rec, pins, d)
        });
        let what = format!("{verb:?} nav={nav} pin={pin}: kill at {k} ({name})");
        kill_at(fx, verb, nav, &dir, k, &what);
        check_serves(fx, &dir, at(k), &what);
        if let Some((rec, _, d)) = &held {
            assert_eq!(
                &digest(&dir, rec),
                d,
                "{what}: the pinned generation changed"
            );
        }
        if second_crash {
            // The recovery run, killed at each of its own points: learn
            // them from an unkilled recovery of a copy of this state.
            let rdir = base.join(format!("k{k}-recover-learn"));
            pre_state(fx, verb, &rdir, nav);
            let rheld = pin.then(|| read_current_pinned(&rdir, |_, _| None).unwrap().unwrap());
            kill_at(fx, verb, nav, &rdir, k, &what);
            let out = cli(verb, fx, &rdir, nav)
                .env(TEST_COUNT_FAULTS_ENV, "1")
                .output()
                .unwrap();
            assert!(out.status.success(), "{what}: recovery failed");
            let rpoints = fault_points(&out, "FAULT ");
            let rpublish = rpoints.iter().position(|p| p == "after_publish").unwrap();
            // The recovered generation: one past whatever the first run
            // left (it may have taken a number on disk).
            let rnew = read_record(&rdir).unwrap().unwrap().generation;
            drop(rheld);
            std::fs::remove_dir_all(&rdir).unwrap();
            for (j, rname) in rpoints.iter().enumerate() {
                let jdir = base.join(format!("k{k}-j{j}"));
                pre_state(fx, verb, &jdir, nav);
                let jheld = pin.then(|| read_current_pinned(&jdir, |_, _| None).unwrap().unwrap());
                kill_at(fx, verb, nav, &jdir, k, &what);
                let jwhat = format!("{what}, then the recovery killed at {j} ({rname})");
                kill_at(fx, verb, nav, &jdir, j, &jwhat);
                let want = if j < rpublish {
                    at(k)
                } else {
                    Some((rnew, ends.new.1.as_str(), ends.new.2))
                };
                check_serves(fx, &jdir, want, &jwhat);
                let out = cli(verb, fx, &jdir, nav).output().unwrap();
                assert!(
                    out.status.success(),
                    "{jwhat}: a clean run after two crashes failed"
                );
                drop(jheld);
                std::fs::remove_dir_all(&jdir).unwrap();
            }
        }
        // A clean run recovers whatever the kill left, then (with the pin
        // released) a second one collects every orphan.
        let out = cli(verb, fx, &dir, nav).output().unwrap();
        assert!(
            out.status.success(),
            "{what}: the next clean run failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rec = read_record(&dir).unwrap().unwrap();
        check_serves(
            fx,
            &dir,
            Some((rec.generation, &ends.new.1, ends.new.2)),
            &what,
        );
        if let Some((prec, pins, d)) = held {
            assert_eq!(
                digest(&dir, &prec),
                d,
                "{what}: pinned generation changed by recovery"
            );
            drop(pins);
        }
        let out = cli(verb, fx, &dir, nav).output().unwrap();
        assert!(out.status.success(), "{what}: second clean run");
        assert_eq!(orphans(&dir), Vec::<String>::new(), "{what}: orphans");
        // Pin files only for the segments CURRENT names (readers create
        // those; GC removes the rest).
        let rec = read_record(&dir).unwrap().unwrap();
        let live = lanternfish_index::locks::record_segments(&rec).unwrap();
        let pins_left: Vec<String> =
            std::fs::read_dir(dir.join(lanternfish_index::locks::PINS_DIR))
                .map(|rd| {
                    rd.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                        .filter(|n| {
                            !live
                                .iter()
                                .any(|l| n.strip_suffix(".lock") == Some(l.as_str()))
                        })
                        .collect()
                })
                .unwrap_or_default();
        assert!(
            pins_left.is_empty(),
            "{what}: stale pin files: {pins_left:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
    eprintln!(
        "{verb:?} nav={nav} pin={pin}: killed at every point k with k % {} == {} of all {n} \
         (publish at {}): {:?}",
        part.of, part.at, ends.publish_at, ends.points
    );
    ends.points
}

// Each case below is one (verb, nav, pin) combination, split into parts
// by kill point (`parts!`). Together they are the cases the former
// `every_point_of_update`, `every_point_of_compaction`,
// `every_point_of_a_rebuild_over_current` and `every_point_of_a_first_build`
// ran one after another.

fn update_plain(part: Part) {
    let p = case_part(&fixture(), Verb::Update, false, false, true, part);
    for want in [
        "update_clean_done",
        "overlay_json_written",
        "manifest_copy_written",
        "trash_moved",
        "trash_removed",
    ] {
        assert!(p.iter().any(|n| n == want), "{want} not reached: {p:?}");
    }
}

parts! { update_plain, 4;
    every_point_of_update_0 = 0,
    every_point_of_update_1 = 1,
    every_point_of_update_2 = 2,
    every_point_of_update_3 = 3,
}

fn update_pinned(part: Part) {
    // A pinned GC collects nothing.
    let p = case_part(&fixture(), Verb::Update, false, true, true, part);
    assert!(!p.iter().any(|n| n == "trash_moved"), "{p:?}");
}

parts! { update_pinned, 4;
    every_point_of_update_pinned_0 = 0,
    every_point_of_update_pinned_1 = 1,
    every_point_of_update_pinned_2 = 2,
    every_point_of_update_pinned_3 = 3,
}

fn update_nav(part: Part) {
    let p = case_part(&fixture(), Verb::Update, true, false, true, part);
    assert!(p.iter().any(|n| n == "nav_renamed"), "{p:?}");
}

parts! { update_nav, 4;
    every_point_of_update_nav_0 = 0,
    every_point_of_update_nav_1 = 1,
    every_point_of_update_nav_2 = 2,
    every_point_of_update_nav_3 = 3,
}

fn compaction_plain(part: Part) {
    case_part(&fixture(), Verb::Compact, false, false, true, part);
}

parts! { compaction_plain, 3;
    every_point_of_compaction_0 = 0,
    every_point_of_compaction_1 = 1,
    every_point_of_compaction_2 = 2,
}

fn compaction_nav_pinned(part: Part) {
    let p = case_part(&fixture(), Verb::Compact, true, true, true, part);
    assert!(p.iter().any(|n| n == "nav_renamed"), "{p:?}");
}

parts! { compaction_nav_pinned, 3;
    every_point_of_compaction_nav_pinned_0 = 0,
    every_point_of_compaction_nav_pinned_1 = 1,
    every_point_of_compaction_nav_pinned_2 = 2,
}

fn rebuild_plain(part: Part) {
    let p = case_part(&fixture(), Verb::Rebuild, false, false, true, part);
    for want in [
        "rebuild_clean_done",
        "rebuild_built",
        "trash_file_moved",
        "trash_removed",
    ] {
        assert!(p.iter().any(|n| n == want), "{want} not reached: {p:?}");
    }
}

parts! { rebuild_plain, 4;
    every_point_of_a_rebuild_over_current_0 = 0,
    every_point_of_a_rebuild_over_current_1 = 1,
    every_point_of_a_rebuild_over_current_2 = 2,
    every_point_of_a_rebuild_over_current_3 = 3,
}

#[test]
fn every_point_of_a_rebuild_over_current_pinned() {
    case(&fixture(), Verb::Rebuild, false, true, false);
}

fn rebuild_nav(part: Part) {
    case_part(&fixture(), Verb::Rebuild, true, false, true, part);
}

parts! { rebuild_nav, 4;
    every_point_of_a_rebuild_over_current_nav_0 = 0,
    every_point_of_a_rebuild_over_current_nav_1 = 1,
    every_point_of_a_rebuild_over_current_nav_2 = 2,
    every_point_of_a_rebuild_over_current_nav_3 = 3,
}

#[test]
fn every_point_of_a_first_build() {
    let p = case(&fixture(), Verb::First, false, false, true);
    assert!(p.iter().any(|n| n == "index_inplace_built"), "{p:?}");
}

#[test]
fn every_point_of_a_first_build_nav() {
    case(&fixture(), Verb::First, true, false, true);
}

/// Disk full during publish: every I/O fault point of every writer fails
/// with ENOSPC from that point on (a disk that stays full), one point per
/// run. The run must fail cleanly (an error exit, not a crash), the old
/// generation must keep serving unchanged, and the next run with room
/// must succeed and leave no orphan. One test per writer.
fn disk_full_at_every_write_fails_closed(verb: Verb) {
    use std::os::unix::process::ExitStatusExt;
    let fx = fixture();
    for nav in [false, true] {
        let base = fx.root.join(format!("enospc-{verb:?}-{nav}"));
        let learn = base.join("learn");
        pre_state(&fx, verb, &learn, nav);
        let out = cli(verb, &fx, &learn, nav)
            .env(TEST_COUNT_FAULTS_ENV, "1")
            .output()
            .unwrap();
        assert!(out.status.success());
        let io = fault_points(&out, "IOFAULT ");
        assert!(!io.is_empty(), "{verb:?}: no I/O fault points");
        let new = read_record(&learn).unwrap().unwrap();
        for want in ["fsync", "publish_rename", "build_rename"] {
            assert!(
                io.iter().any(|p| p == want),
                "{verb:?}: {want} not reached: {io:?}"
            );
        }
        let mut after_publish = 0;
        for (k, name) in io.iter().enumerate() {
            let what = format!("{verb:?} nav={nav}: ENOSPC from {k} ({name})");
            let dir = base.join(format!("k{k}"));
            let pre = pre_state(&fx, verb, &dir, nav);
            let before = std::fs::read(dir.join(CURRENT_FILE)).ok();
            let out = cli(verb, &fx, &dir, nav)
                .env(TEST_ENOSPC_AT_ENV, k.to_string())
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert_eq!(out.status.signal(), None, "{what}: crashed: {err}");
            assert!(!out.status.success(), "{what}: succeeded on a full disk");
            assert!(
                err.contains("No space left on device") || err.contains("os error 28"),
                "{what}: the error must say why: {err}"
            );
            // Before the CURRENT rename: CURRENT is unchanged and the old
            // generation serves. After it (the directory fsync, GC): the
            // new generation is published and complete, and the run
            // still reports the error (its durability is not known).
            let now = std::fs::read(dir.join(CURRENT_FILE)).ok();
            if now == before {
                let old = pre.as_ref().map(|r| {
                    (
                        r.generation,
                        r.manifest_fingerprint.as_str(),
                        nav && verb != Verb::First,
                    )
                });
                check_serves(&fx, &dir, old, &what);
            } else {
                after_publish += 1;
                let rec = read_record(&dir).unwrap().unwrap();
                check_serves(
                    &fx,
                    &dir,
                    Some((rec.generation, &new.manifest_fingerprint, nav)),
                    &what,
                );
            }
            let out = cli(verb, &fx, &dir, nav).output().unwrap();
            assert!(
                out.status.success(),
                "{what}: the run with room failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let rec = read_record(&dir).unwrap().unwrap();
            check_serves(
                &fx,
                &dir,
                Some((rec.generation, &new.manifest_fingerprint, nav)),
                &what,
            );
            assert_eq!(orphans(&dir), Vec::<String>::new(), "{what}: orphans");
            std::fs::remove_dir_all(&dir).unwrap();
        }
        eprintln!(
            "ENOSPC {verb:?} nav={nav}: {} points, {after_publish} after the CURRENT rename: \
             {io:?}",
            io.len()
        );
    }
}

#[test]
fn disk_full_at_every_write_of_update_fails_closed() {
    disk_full_at_every_write_fails_closed(Verb::Update);
}

#[test]
fn disk_full_at_every_write_of_compaction_fails_closed() {
    disk_full_at_every_write_fails_closed(Verb::Compact);
}

#[test]
fn disk_full_at_every_write_of_a_rebuild_fails_closed() {
    disk_full_at_every_write_fails_closed(Verb::Rebuild);
}

#[test]
fn disk_full_at_every_write_of_a_first_build_fails_closed() {
    disk_full_at_every_write_fails_closed(Verb::First);
}
