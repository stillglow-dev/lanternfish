//! Nav sidecars in the index path (docs/design/nav.md §9.3, slice 2).
//!
//! Every test is offline and local. Records come from the in-process
//! backend unless the test is about the worker (timeouts, crashes,
//! infrastructure failures), which runs this crate's own binary as
//! `lanternfish __nav-worker` (`CARGO_BIN_EXE_lanternfish`).

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use common::{ref_at, repo_entry, tree_commit};
use lanternfish_core::{Engine, HitSet, Manifest, SearchOpts};
use lanternfish_index::nav::{NAV_FILE, NAV_TMP_FILE, NavBuild, NavLookup, NavView};
use lanternfish_index::snapshot::{CURRENT_FILE, SEGMENTS_DIR, read_record};
use lanternfish_index::update::{TEST_COUNT_FAULTS_ENV, TEST_CRASH_AT_ENV};
use lanternfish_index::{SpikeEngine, update};
use lanternfish_nav::{NavLimits, ParseBackend, Status, WorkerCommand, WorkerConfig, grammar_of};

const GO_A: &[u8] = b"package a\n\n// Alpha is documented.\nfunc Alpha() int { return 1 }\n";
const RS_LIB: &[u8] = b"/// Lib.\npub fn beta() -> u32 { 2 }\npub struct Gamma;\n";
const GO_M: &[u8] = b"package m\n\nvar Delta = \"delta\"\n";
const PY_B: &[u8] = b"class Epsilon:\n    zeta = 1\n\ndef eta():\n    return 'eta'\n";
const RS_LIB2: &[u8] = b"pub fn beta() -> u32 { 3 }\npub const THETA: u32 = 9;\n";
const C_X: &[u8] = b"#define IOTA 1\nint kappa(void) { return IOTA; }\n";
const TXT: &[u8] = b"plain words, no grammar\n";

fn worker_cmd() -> WorkerCommand {
    WorkerCommand {
        program: PathBuf::from(env!("CARGO_BIN_EXE_lanternfish")),
        args: vec!["__nav-worker".into()],
    }
}

fn worker_build(hook: Option<&str>, backstop_ms: u64) -> NavBuild {
    let mut cfg = WorkerConfig::new(worker_cmd());
    cfg.workers = 2;
    cfg.backstop = Duration::from_millis(backstop_ms);
    cfg.test_hook = hook.map(str::to_owned);
    NavBuild::new(ParseBackend::Worker(cfg))
}

fn broken_build() -> NavBuild {
    let mut cfg = WorkerConfig::new(WorkerCommand {
        program: PathBuf::from("/nonexistent/lanternfish-nav-worker"),
        args: Vec::new(),
    });
    cfg.test_hook = None;
    NavBuild::new(ParseBackend::Worker(cfg))
}

fn manifest(mirror: &Path, refs: &[(&str, &(String, String))]) -> Manifest {
    let mut m = Manifest {
        format_version: 1,
        tier: "nav".into(),
        repos: vec![repo_entry(
            "synth/nav",
            mirror,
            refs.iter().map(|(n, c)| ref_at(n, c)).collect(),
        )],
    };
    m.sort();
    m
}

fn engine(nav: Option<NavBuild>) -> SpikeEngine {
    match nav {
        Some(n) => SpikeEngine::legacy_d2().with_nav(n),
        None => SpikeEngine::legacy_d2(),
    }
}

/// Every occurrence's lookup, by (repo, ref, path), with its grammar.
type Lookups = BTreeMap<(String, String, String), NavLookup>;

fn lookups(e: &SpikeEngine, scheme: [u8; 32]) -> (bool, Lookups) {
    let snap = e.snapshot().unwrap();
    let g = snap.as_generation();
    let view = NavView::open(g, scheme).unwrap();
    let mut out = BTreeMap::new();
    for (repo, rf, path, _) in snap.occurrences().unwrap() {
        let Some(gr) = grammar_of(&path) else {
            continue;
        };
        let r = g
            .live_refs()
            .iter()
            .position(|l| l.repo == repo && l.name == rf)
            .unwrap() as u32;
        let d = g.lookup(r, &path).unwrap().unwrap();
        out.insert((repo, rf, path), view.lookup(d, gr));
    }
    assert_eq!(view.missing_records(), 0, "a lookup hit the no-record case");
    assert_eq!(view.invalid_records(), 0, "a record did not decode");
    (view.available(), out)
}

fn borrowed(v: &[(String, Vec<u8>)]) -> Vec<(&str, &[u8])> {
    v.iter().map(|(p, d)| (p.as_str(), d.as_slice())).collect()
}

fn all_records(l: &Lookups) -> bool {
    l.values().all(|v| matches!(v, NavLookup::Record(_)))
}

fn nav_report(stats: &lanternfish_core::IndexStats) -> &serde_json::Value {
    stats.extra.get("nav").expect("a nav report")
}

fn read(p: &Path) -> Vec<u8> {
    std::fs::read(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn segment_dirs(dir: &Path) -> Vec<PathBuf> {
    let rec = read_record(dir).unwrap().unwrap();
    let mut v = vec![dir.join(&rec.base.dir)];
    if let Some(o) = rec.overlay {
        v.push(dir.join(o.dir));
    }
    v
}

/// The step manifests of the incremental sequence (§9.3): base, a
/// rename-only step (`a.txt` -> `a.go`, no new blob: a doc-less
/// overlay), add, delete, and a branch derived from main.
fn sequence(mirror: &Path) -> Vec<Manifest> {
    let base: Vec<(&str, &[u8])> = vec![("src/lib.rs", RS_LIB), ("notes.md", TXT)];
    let with = |extra: &[(&'static str, &'static [u8])]| {
        let mut v = base.clone();
        v.extend_from_slice(extra);
        v
    };
    let c0 = tree_commit(
        mirror,
        "refs/heads/main",
        &with(&[("a.txt", GO_A), ("m.go", GO_M)]),
    );
    let c1 = tree_commit(
        mirror,
        "refs/heads/main",
        &with(&[("a.go", GO_A), ("m.go", GO_M)]),
    );
    let c2 = tree_commit(
        mirror,
        "refs/heads/main",
        &with(&[("a.go", GO_A), ("m.go", GO_M), ("b.py", PY_B)]),
    );
    let c3 = tree_commit(
        mirror,
        "refs/heads/main",
        &with(&[("a.go", GO_A), ("b.py", PY_B)]),
    );
    let f4 = tree_commit(
        mirror,
        "refs/heads/feat",
        &[
            ("a.go", GO_A),
            ("src/lib.rs", RS_LIB2),
            ("notes.md", TXT),
            ("b.py", PY_B),
            ("x.c", C_X),
            ("x.h", C_X),
        ],
    );
    vec![
        manifest(mirror, &[("refs/heads/main", &c0)]),
        manifest(mirror, &[("refs/heads/main", &c1)]),
        manifest(mirror, &[("refs/heads/main", &c2)]),
        manifest(mirror, &[("refs/heads/main", &c3)]),
        manifest(
            mirror,
            &[("refs/heads/main", &c3), ("refs/heads/feat", &f4)],
        ),
    ]
}

/// Search is unchanged by nav (§9.3): the fixture corpus's index files are
/// byte-identical with nav on and off, and the golden queries return the
/// same `HitSet`s, equal to the oracle's. The same holds for every file
/// of an update sequence and a compaction, `CURRENT` included.
#[test]
fn search_is_unchanged_by_nav() {
    let t = tempfile::tempdir().unwrap();
    let m = lanternfish_core::fixtures::build(&t.path().join("fx")).unwrap();
    let (off, on) = (t.path().join("off"), t.path().join("on"));
    let mut e_off = engine(None);
    e_off.index(&m, &off).unwrap();
    let mut e_on = engine(Some(NavBuild::in_process()));
    let st = e_on.index(&m, &on).unwrap();
    assert_eq!(nav_report(&st)["written"], true);
    assert!(on.join(NAV_FILE).exists() && !off.join(NAV_FILE).exists());
    for f in ["lanternfish.idx", "content.bin", CURRENT_FILE] {
        assert_eq!(read(&off.join(f)), read(&on.join(f)), "{f} differs");
    }
    let cases = lanternfish_core::fixtures::golden().unwrap();
    assert!(!cases.is_empty());
    let opts = SearchOpts {
        exhaustive: true,
        include_line_text: true,
        ..Default::default()
    };
    for c in &cases {
        let a: HitSet = e_off
            .search(&c.query, &opts)
            .unwrap()
            .hits
            .into_iter()
            .collect();
        let b: HitSet = e_on
            .search(&c.query, &opts)
            .unwrap()
            .hits
            .into_iter()
            .collect();
        assert_eq!(a, b, "query {} differs with nav", c.query.id);
        assert_eq!(
            b,
            c.expected_set(),
            "query {} differs from the oracle",
            c.query.id
        );
    }

    // An update sequence and a compaction, nav on and off.
    let mirror = t.path().join("seq.git");
    let steps = sequence(&mirror);
    let (off, on) = (t.path().join("seq-off"), t.path().join("seq-on"));
    let mut e_off = engine(None);
    let mut e_on = engine(Some(NavBuild::in_process()));
    e_off.index(&steps[0], &off).unwrap();
    e_on.index(&steps[0], &on).unwrap();
    let same = |what: &str| {
        let (a, b) = (segment_dirs(&off), segment_dirs(&on));
        assert_eq!(a.len(), b.len());
        for (x, y) in a.iter().zip(&b) {
            for f in ["lanternfish.idx", "content.bin", "overlay.json"] {
                let (px, py) = (x.join(f), y.join(f));
                assert_eq!(px.exists(), py.exists(), "{what}: {f}");
                if px.exists() {
                    assert_eq!(read(&px), read(&py), "{what}: {} differs", py.display());
                }
            }
        }
        assert_eq!(
            read(&off.join(CURRENT_FILE)),
            read(&on.join(CURRENT_FILE)),
            "{what}: CURRENT differs"
        );
    };
    same("index");
    for (i, m) in steps.iter().enumerate().skip(1) {
        e_off.update(m, &off).unwrap();
        e_on.update(m, &on).unwrap();
        same(&format!("update {i}"));
    }
    e_off.compact(steps.last().unwrap(), &off).unwrap();
    e_on.compact(steps.last().unwrap(), &on).unwrap();
    same("compact");
}

/// Incremental equivalence (§9.3): after every step of the sequence, every
/// `(doc, grammar)` lookup of the updated generation equals a from-scratch
/// build's, reused records included, and no lookup hits the no-record
/// case. The rename-only step makes a doc-less overlay whose nav file
/// binds through `overlay.json` and holds the `base_doc` record.
#[test]
fn incremental_equals_from_scratch() {
    let t = tempfile::tempdir().unwrap();
    let mirror = t.path().join("seq.git");
    let steps = sequence(&mirror);
    let nb = NavBuild::in_process();
    let dir = t.path().join("inc");
    let mut e = engine(Some(nb.clone()));
    e.index(&steps[0], &dir).unwrap();
    for (i, m) in steps.iter().enumerate() {
        if i > 0 {
            let st = e.update(m, &dir).unwrap();
            assert_eq!(nav_report(&st)["written"], true, "step {i}: {st:?}");
            if i == 1 {
                // Rename only: no new blob, no index files in the overlay.
                let rec = read_record(&dir).unwrap().unwrap();
                let ov = rec.overlay.as_ref().unwrap();
                assert_eq!(ov.docs, 0, "the rename-only overlay has docs");
                assert!(!dir.join(&ov.dir).join("lanternfish.idx").exists());
                assert!(dir.join(&ov.dir).join(NAV_FILE).exists());
                assert!(nav_report(&st)["base_doc_records"].as_u64().unwrap() >= 1);
                assert_eq!(nav_report(&st)["parsed"], 1, "only (a.txt blob, go)");
            }
            if i >= 2 {
                // Records the previous overlay held are copied.
                assert!(nav_report(&st)["reused"].as_u64().unwrap() >= 1, "step {i}");
            }
        }
        let (avail, got) = lookups(&e, nb.scheme());
        assert!(avail, "step {i}: not nav-available");
        assert!(all_records(&got), "step {i}: {got:?}");
        let fresh_dir = t.path().join(format!("fresh-{i}"));
        let mut f = engine(Some(nb.clone()));
        f.index(m, &fresh_dir).unwrap();
        let (favail, want) = lookups(&f, nb.scheme());
        assert!(favail);
        assert_eq!(got, want, "step {i}: lookups differ from a fresh build");
        if i == 1 {
            assert!(got.keys().any(|k| k.2 == "a.go"));
        }
    }
}

/// A `timeout` record (from the `hang-on` hook) is copied by the next
/// update, not parsed again; a larger configured backstop parses it again
/// (§6.4, A5).
#[test]
fn timeout_records_are_reused_until_the_backstop_grows() {
    let t = tempfile::tempdir().unwrap();
    let mirror = t.path().join("to.git");
    let mark = b"// LF_NAV_HANG_MARK\n";
    let hang: Vec<u8> = [GO_M, mark.as_slice()].concat();
    let c0 = tree_commit(&mirror, "refs/heads/main", &[("m.go", GO_M)]);
    let c1 = tree_commit(
        &mirror,
        "refs/heads/main",
        &[("m.go", GO_M), ("h.go", &hang)],
    );
    let c2 = tree_commit(
        &mirror,
        "refs/heads/main",
        &[("m.go", GO_M), ("h.go", &hang), ("a.go", GO_A)],
    );
    let c3 = tree_commit(
        &mirror,
        "refs/heads/main",
        &[
            ("m.go", GO_M),
            ("h.go", &hang),
            ("a.go", GO_A),
            ("x.c", C_X),
        ],
    );
    let ms: Vec<Manifest> = [&c0, &c1, &c2, &c3]
        .iter()
        .map(|c| manifest(&mirror, &[("refs/heads/main", c)]))
        .collect();
    let dir = t.path().join("ix");
    let short = worker_build(Some("hang-on:LF_NAV_HANG_MARK"), 300);
    let mut e = engine(Some(short.clone()));
    e.index(&ms[0], &dir).unwrap();
    let st = e.update(&ms[1], &dir).unwrap();
    assert_eq!(nav_report(&st)["by_status"]["timeout"], 1, "{st:?}");
    let h_status = |e: &SpikeEngine| {
        let (_, l) = lookups(e, short.scheme());
        match &l[&("synth/nav".into(), "refs/heads/main".into(), "h.go".into())] {
            NavLookup::Record(r) => r.status,
            other => panic!("h.go: {other:?}"),
        }
    };
    assert_eq!(h_status(&e), Status::Timeout { backstop_ms: 300 });
    // Same backstop: copied, never parsed again.
    let st = e.update(&ms[2], &dir).unwrap();
    let r = nav_report(&st);
    assert_eq!(r["parsed"], 1, "only a.go: {r}");
    assert_eq!(r["timeouts_retried"], 0);
    assert_eq!(h_status(&e), Status::Timeout { backstop_ms: 300 });
    // A larger backstop (and no hang): parsed again, now ok.
    let long = worker_build(None, 20_000);
    assert_eq!(
        long.scheme(),
        short.scheme(),
        "the backstop is not in the scheme"
    );
    let mut e = engine(Some(long));
    let st = e.update(&ms[3], &dir).unwrap();
    let r = nav_report(&st);
    assert_eq!(r["timeouts_retried"], 1, "{r}");
    assert_eq!(r["parsed"], 2, "h.go again and x.c: {r}");
    assert_eq!(h_status(&e), Status::Ok);
    // The in-process backend never parses a timeout again (no backstop).
    let mut e = engine(Some(NavBuild::in_process()));
    let st = e.update(&ms[2], &dir).unwrap();
    assert_eq!(nav_report(&st)["timeouts_retried"], 0);
}

/// Compaction reuses every record under an unchanged scheme and parses
/// everything under a bumped one (§9.3).
#[test]
fn compaction_reuses_or_reparses_by_scheme() {
    let t = tempfile::tempdir().unwrap();
    let mirror = t.path().join("seq.git");
    let steps = sequence(&mirror);
    let nb = NavBuild::in_process();
    let dir = t.path().join("ix");
    let mut e = engine(Some(nb.clone()));
    e.index(&steps[0], &dir).unwrap();
    for m in &steps[1..] {
        e.update(m, &dir).unwrap();
    }
    let last = steps.last().unwrap();
    let st = e.compact(last, &dir).unwrap();
    let r = nav_report(&st);
    assert_eq!(r["parsed"], 0, "{r}");
    assert_eq!(r["reused"], r["records"], "{r}");
    let (avail, before) = lookups(&e, nb.scheme());
    assert!(avail && all_records(&before));

    let mut bumped = nb.clone();
    bumped.limits = NavLimits {
        max_line_bytes: nb.limits.max_line_bytes - 1,
        ..nb.limits
    };
    assert_ne!(bumped.scheme(), nb.scheme());
    let mut e = engine(Some(bumped.clone()));
    let st = e.compact(last, &dir).unwrap();
    let r = nav_report(&st);
    assert_eq!(r["reused"], 0, "{r}");
    assert_eq!(r["parsed"], r["records"], "{r}");
    assert!(r["records"].as_u64().unwrap() > 0);
    let (avail, _) = lookups(&e, bumped.scheme());
    assert!(avail);
    let (avail_old, _) = lookups(&e, nb.scheme());
    assert!(!avail_old, "the old scheme must not read the new files");
}

/// Kill a writer at every fault point (`LANTERNFISH_TEST_CRASH_AT`); after
/// each kill the index is the old or the new generation, nav-available
/// (both generations have nav), every lookup is a record, and the next
/// writer cleans up and succeeds (§9.3). Covers `update` and `compact`.
#[test]
fn kill_at_every_fault_point_leaves_a_bound_generation() {
    let t = tempfile::tempdir().unwrap();
    let mirror = t.path().join("seq.git");
    let steps = sequence(&mirror);
    let paths: Vec<PathBuf> = steps
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let p = t.path().join(format!("m{i}.json"));
            m.save(&p).unwrap();
            p
        })
        .collect();
    let nb = NavBuild::in_process();
    let run = |verb: &str, m: &Path, dir: &Path, crash_at: Option<usize>, count: bool| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_lanternfish"));
        c.args([verb, "--manifest"])
            .arg(m)
            .arg("--index-dir")
            .arg(dir)
            .args(["--nav", "--nav-in-process"])
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        if let Some(k) = crash_at {
            c.env(TEST_CRASH_AT_ENV, k.to_string());
        }
        if count {
            c.env(TEST_COUNT_FAULTS_ENV, "1");
        }
        c.output().unwrap()
    };
    let fresh = |name: &str| {
        let dir = t.path().join(name);
        let mut e = engine(Some(nb.clone()));
        e.index(&steps[0], &dir).unwrap();
        e.update(&steps[1], &dir).unwrap();
        dir
    };
    for (verb, m) in [
        ("update", &paths[2]),
        ("update", &paths[4]),
        ("compact", &paths[1]),
    ] {
        let tag = format!("{verb}-{}", m.file_name().unwrap().to_string_lossy());
        let probe = fresh(&format!("probe-{tag}"));
        let out = run(verb, m, &probe, None, true);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let new = read_record(&probe).unwrap().unwrap().generation;
        let points: Vec<String> = String::from_utf8_lossy(&out.stderr)
            .lines()
            .filter_map(|l| l.strip_prefix("FAULT "))
            .map(str::to_owned)
            .collect();
        assert!(
            points.iter().any(|p| p.ends_with("nav_tmp_written"))
                && points.iter().any(|p| p.ends_with("nav_renamed")),
            "{verb}: nav fault points missing: {points:?}"
        );
        for (k, point) in points.iter().enumerate() {
            let dir = fresh(&format!("{tag}-{k}"));
            let old = read_record(&dir).unwrap().unwrap().generation;
            let out = run(verb, m, &dir, Some(k), false);
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(out.status.signal(), Some(9), "{verb} at {}", point);
            let mut e = SpikeEngine::legacy_d2();
            e.open_current(&dir).unwrap();
            let now = e.snapshot().unwrap().generation();
            assert!(
                now == old || now == new,
                "{verb} at {}: generation {now}",
                point
            );
            let (avail, l) = lookups(&e, nb.scheme());
            assert!(avail && all_records(&l), "{verb} at {}: {l:?}", point);
            // The next writer cleans up and leaves a nav-available result.
            let out = run(verb, m, &dir, None, false);
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let mut e = SpikeEngine::legacy_d2();
            e.open_current(&dir).unwrap();
            let (avail, l) = lookups(&e, nb.scheme());
            assert!(avail && all_records(&l), "after {verb} at {}", point);
            for s in segment_dirs(&dir) {
                assert!(!s.join(NAV_TMP_FILE).exists());
            }
        }
    }
}

/// A planted or mispaired file reads as absent (§6.2, R13): another
/// segment's file, a file with another scheme, a flipped byte, and a base
/// file planted into an overlay. Each makes the generation unavailable.
#[test]
fn planted_or_mispaired_files_are_absent() {
    let t = tempfile::tempdir().unwrap();
    let mirror = t.path().join("seq.git");
    let steps = sequence(&mirror);
    let nb = NavBuild::in_process();
    let build = |name: &str, m: &Manifest, nav: &NavBuild| {
        let dir = t.path().join(name);
        let mut e = engine(Some(nav.clone()));
        e.index(m, &dir).unwrap();
        (dir, e)
    };
    let (a, ea) = build("a", &steps[0], &nb);
    let (b, eb) = build("b", &steps[1], &nb);
    assert!(lookups(&ea, nb.scheme()).0 && lookups(&eb, nb.scheme()).0);
    let good_a = read(&a.join(NAV_FILE));
    let reopen = |dir: &Path| {
        let mut e = SpikeEngine::legacy_d2();
        e.open_current(dir).unwrap();
        e
    };
    // Wrong binding: b's file beside a's index.
    std::fs::copy(b.join(NAV_FILE), a.join(NAV_FILE)).unwrap();
    assert!(
        !lookups(&reopen(&a), nb.scheme()).0,
        "foreign file accepted"
    );
    // Wrong scheme: a file built under other limits is bound but foreign.
    let mut other = nb.clone();
    other.limits.max_nesting -= 1;
    let (c, _) = build("c", &steps[0], &other);
    std::fs::copy(c.join(NAV_FILE), a.join(NAV_FILE)).unwrap();
    let e = reopen(&a);
    assert!(!lookups(&e, nb.scheme()).0, "foreign scheme accepted");
    assert!(lookups(&e, other.scheme()).0, "same index, same binding");
    // Any flipped byte.
    for at in [0usize, 30, 60, 100, good_a.len() / 2, good_a.len() - 1] {
        let mut bad = good_a.clone();
        bad[at] ^= 0x40;
        std::fs::write(a.join(NAV_FILE), &bad).unwrap();
        assert!(
            !lookups(&reopen(&a), nb.scheme()).0,
            "flip at {at} accepted"
        );
    }
    std::fs::write(a.join(NAV_FILE), &good_a).unwrap();
    assert!(lookups(&reopen(&a), nb.scheme()).0);
    // The base file planted into an overlay; then the overlay file deleted.
    let mut e = engine(Some(nb.clone()));
    e.open_current(&a).unwrap();
    e.update(&steps[1], &a).unwrap();
    let ov = segment_dirs(&a)[1].clone();
    let good_ov = read(&ov.join(NAV_FILE));
    std::fs::write(ov.join(NAV_FILE), &good_a).unwrap();
    assert!(
        !lookups(&reopen(&a), nb.scheme()).0,
        "base file accepted as overlay"
    );
    std::fs::remove_file(ov.join(NAV_FILE)).unwrap();
    let e = reopen(&a);
    let (avail, l) = lookups(&e, nb.scheme());
    assert!(
        !avail,
        "a base with nav and an overlay without must be unavailable"
    );
    assert!(l.values().all(|v| *v == NavLookup::Unavailable));
    std::fs::write(ov.join(NAV_FILE), &good_ov).unwrap();
    assert!(lookups(&reopen(&a), nb.scheme()).0);
    // Another doc-less overlay over the same base (m.go renamed m.txt):
    // its file binds through its own `overlay.json` only.
    let cm = tree_commit(
        &mirror,
        "refs/heads/other",
        &[
            ("src/lib.rs", RS_LIB),
            ("notes.md", TXT),
            ("a.txt", GO_A),
            ("m.txt", GO_M),
        ],
    );
    let (d, _) = build("d", &steps[0], &nb);
    let mut e = engine(Some(nb.clone()));
    e.open_current(&d).unwrap();
    e.update(&manifest(&mirror, &[("refs/heads/main", &cm)]), &d)
        .unwrap();
    let ov_d = segment_dirs(&d)[1].clone();
    assert_eq!(read_record(&d).unwrap().unwrap().overlay.unwrap().docs, 0);
    std::fs::copy(ov_d.join(NAV_FILE), ov.join(NAV_FILE)).unwrap();
    let e = reopen(&a);
    let g = e.snapshot().unwrap().as_generation();
    assert!(
        !NavView::open(g, nb.scheme()).unwrap().available(),
        "another doc-less overlay's file accepted"
    );
    std::fs::write(ov.join(NAV_FILE), &good_ov).unwrap();
}

/// An `index` rebuild never pairs an old nav file with the new index
/// (§6.3): a rebuild without nav has no file, and a rebuild whose blob
/// list is unchanged but whose names changed binds differently. (Over a
/// directory with `CURRENT` the rebuild writes a new base segment, design
/// `serving-incremental.md` §2.3, so the files are planted in the base the
/// current generation names.)
#[test]
fn a_rebuild_leaves_no_stale_pairing() {
    let t = tempfile::tempdir().unwrap();
    let mirror = t.path().join("seq.git");
    let steps = sequence(&mirror);
    let nb = NavBuild::in_process();
    let dir = t.path().join("ix");
    let base = |dir: &Path| dir.join(read_record(dir).unwrap().unwrap().base.dir);
    let mut e = engine(Some(nb.clone()));
    e.index(&steps[0], &dir).unwrap();
    assert!(lookups(&e, nb.scheme()).0);
    let old = read(&base(&dir).join(NAV_FILE));
    // Rebuild without nav: no file, nothing is available.
    let mut off = engine(None);
    off.index(&steps[0], &dir).unwrap();
    assert!(!base(&dir).join(NAV_FILE).exists());
    assert!(
        !dir.join(NAV_FILE).exists(),
        "the old base's file went with it"
    );
    assert!(!lookups(&off, nb.scheme()).0);
    // The same file planted back still binds (same index bytes).
    std::fs::write(base(&dir).join(NAV_FILE), &old).unwrap();
    let mut e = SpikeEngine::legacy_d2();
    e.open_current(&dir).unwrap();
    assert!(lookups(&e, nb.scheme()).0);
    // steps[1] has exactly steps[0]'s blobs, with a.txt renamed a.go.
    let mut e = engine(Some(nb.clone()));
    e.index(&steps[1], &dir).unwrap();
    let blobs = |e: &SpikeEngine| e.snapshot().unwrap().base().meta().blobs.clone();
    let mut e1 = engine(None);
    e1.index(&steps[0], &t.path().join("ref0")).unwrap();
    assert_eq!(blobs(&e), blobs(&e1), "the rename keeps the blob list");
    let (avail, l) = lookups(&e, nb.scheme());
    assert!(avail && all_records(&l));
    std::fs::write(base(&dir).join(NAV_FILE), &old).unwrap();
    let mut e = SpikeEngine::legacy_d2();
    e.open_current(&dir).unwrap();
    assert!(
        !lookups(&e, nb.scheme()).0,
        "a nav file of the same blobs under other names was accepted"
    );
}

/// GC (§6.3): after a compaction moves the base out of the index root, the
/// root's `nav.lfnav` (and a stray `.tmp`) go with the old in-place files;
/// while the base is in place, a writer's cleanup removes only the stray
/// `.tmp`.
#[test]
fn gc_collects_in_place_nav_files() {
    let t = tempfile::tempdir().unwrap();
    let mirror = t.path().join("seq.git");
    let steps = sequence(&mirror);
    let dir = t.path().join("ix");
    let mut e = engine(Some(NavBuild::in_process()));
    e.index(&steps[0], &dir).unwrap();
    std::fs::write(dir.join(NAV_TMP_FILE), b"stray").unwrap();
    e.update(&steps[1], &dir).unwrap();
    assert!(
        dir.join(NAV_FILE).exists(),
        "the live in-place file was removed"
    );
    assert!(
        !dir.join(NAV_TMP_FILE).exists(),
        "the stray tmp survived cleanup"
    );
    std::fs::write(dir.join(NAV_TMP_FILE), b"stray").unwrap();
    e.compact(&steps[1], &dir).unwrap();
    let rec = read_record(&dir).unwrap().unwrap();
    assert_ne!(rec.base.dir, ".");
    for f in [NAV_FILE, NAV_TMP_FILE, "lanternfish.idx", "content.bin"] {
        assert!(
            !dir.join(f).exists(),
            "{f} left in the root after compaction"
        );
    }
    assert!(dir.join(&rec.base.dir).join(NAV_FILE).exists());
    assert!(!dir.join(SEGMENTS_DIR).read_dir().unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("trash-")
    }));
}

/// `nav strip` removes nav files only from segments `CURRENT` does not
/// name, never from the live generation.
#[test]
fn strip_never_touches_the_live_generation() {
    let t = tempfile::tempdir().unwrap();
    let mirror = t.path().join("seq.git");
    let steps = sequence(&mirror);
    let nb = NavBuild::in_process();
    let dir = t.path().join("ix");
    let mut e = engine(Some(nb.clone()));
    e.index(&steps[0], &dir).unwrap();
    e.update(&steps[1], &dir).unwrap();
    // An unpublished segment with a nav file (as a killed update leaves).
    let orphan = dir.join(SEGMENTS_DIR).join("ov-99999999");
    std::fs::create_dir_all(&orphan).unwrap();
    std::fs::write(orphan.join(NAV_FILE), b"x").unwrap();
    std::fs::write(dir.join(NAV_TMP_FILE), b"x").unwrap();
    let r = lanternfish_index::nav::strip(&dir).unwrap();
    assert_eq!(r.removed.len(), 2, "{r:?}");
    assert!(!orphan.join(NAV_FILE).exists() && !dir.join(NAV_TMP_FILE).exists());
    for s in segment_dirs(&dir) {
        assert!(s.join(NAV_FILE).exists(), "{} stripped", s.display());
    }
    let mut e = SpikeEngine::legacy_d2();
    e.open_current(&dir).unwrap();
    assert!(lookups(&e, nb.scheme()).0);
}

/// Infrastructure failure (§5, O20): with a worker pool that cannot start,
/// an update or a compaction of a nav-available generation returns an
/// error and publishes nothing (`CURRENT` byte-identical); a first build,
/// an update of a nav-less generation, and a compaction of a nav-less
/// generation publish without nav.
#[test]
fn infrastructure_failure_publishes_nothing_on_a_nav_generation() {
    let t = tempfile::tempdir().unwrap();
    let mirror = t.path().join("seq.git");
    let steps = sequence(&mirror);
    let broken = broken_build();
    // First build: published, no nav file.
    let dir = t.path().join("first");
    let mut e = engine(Some(broken.clone()));
    let st = e.index(&steps[0], &dir).unwrap();
    assert_eq!(nav_report(&st)["written"], false, "{st:?}");
    assert_eq!(nav_report(&st)["infra_error"], "Spawn");
    assert!(read_record(&dir).unwrap().is_some() && !dir.join(NAV_FILE).exists());
    // Update of a nav-less generation: no worker is needed, it publishes.
    let st = e.update(&steps[1], &dir).unwrap();
    assert_eq!(nav_report(&st)["written"], false);
    // Compaction of a nav-less generation: publishes without nav.
    let st = e.compact(&steps[1], &dir).unwrap();
    assert_eq!(nav_report(&st)["written"], false);
    assert_eq!(nav_report(&st)["infra_error"], "Spawn");

    // A nav-available generation holding a `timeout` record (backstop
    // 300 ms): a compaction with the same scheme reuses every record and
    // needs a worker only to retry that timeout under the broken pool's
    // larger backstop.
    let dir = t.path().join("navgen");
    let hang: Vec<u8> = [GO_M, b"// LF_NAV_HANG_MARK\n".as_slice()].concat();
    let c0 = tree_commit(
        &mirror,
        "refs/heads/hang",
        &[("h.go", &hang), ("a.go", GO_A)],
    );
    let c1 = tree_commit(
        &mirror,
        "refs/heads/hang",
        &[("h.go", &hang), ("a.go", GO_A), ("b.py", PY_B)],
    );
    let (m0, m1) = (
        manifest(&mirror, &[("refs/heads/main", &c0)]),
        manifest(&mirror, &[("refs/heads/main", &c1)]),
    );
    let mut good = engine(Some(worker_build(Some("hang-on:LF_NAV_HANG_MARK"), 300)));
    let st = good.index(&m0, &dir).unwrap();
    assert_eq!(nav_report(&st)["by_status"]["timeout"], 1);
    let before = read(&dir.join(CURRENT_FILE));
    let mut bad = engine(Some(broken.clone()));
    let err = bad.update(&m1, &dir).unwrap_err();
    assert!(
        format!("{err:#}").contains("nothing was published"),
        "{err:#}"
    );
    assert_eq!(read(&dir.join(CURRENT_FILE)), before, "update published");
    let err = update::compact_with_nav(
        &dir,
        &m0,
        &lanternfish_core::SkipRules::LEGACY_D2,
        None,
        Some(&broken),
    )
    .unwrap_err();
    assert!(
        format!("{err:#}").contains("nothing was published"),
        "{err:#}"
    );
    assert_eq!(
        read(&dir.join(CURRENT_FILE)),
        before,
        "compaction published"
    );
    // The next good writer cleans up the unpublished segments.
    let mut good = engine(Some(NavBuild::in_process()));
    good.update(&m1, &dir).unwrap();
    let (avail, l) = lookups(&good, NavBuild::in_process().scheme());
    assert!(avail && all_records(&l));
}

/// Hidden-only crashes cannot leak (§9.3, A1): A indexes a visible branch
/// and a hidden one whose 100 extra blobs crash the worker; R indexes the
/// visible branch only. Through the worker backend, A is nav-available as
/// R is, and every visible lookup on A equals R's.
#[test]
fn hidden_only_crashes_leave_visible_records_equal() {
    let t = tempfile::tempdir().unwrap();
    let mirror = t.path().join("hc.git");
    let visible: Vec<(String, Vec<u8>)> = vec![
        ("a.go".into(), GO_A.to_vec()),
        ("src/lib.rs".into(), RS_LIB.to_vec()),
        ("b.py".into(), PY_B.to_vec()),
        ("x.c".into(), C_X.to_vec()),
        ("notes.md".into(), TXT.to_vec()),
        // The same blob as a hidden `.go` file, visible as text.
        ("shared.txt".into(), GO_M.to_vec()),
    ];
    let mut hidden = visible.clone();
    hidden.push(("shared.go".into(), GO_M.to_vec()));
    for i in 0..100 {
        hidden.push((
            format!("secret/c{i}.go"),
            format!("package s\n// LF_NAV_CRASH_MARK {i}\nfunc S{i}() {{}}\n").into_bytes(),
        ));
    }
    let cv = tree_commit(&mirror, "refs/heads/main", &borrowed(&visible));
    let ch = tree_commit(&mirror, "refs/heads/secret", &borrowed(&hidden));
    let a = manifest(
        &mirror,
        &[("refs/heads/main", &cv), ("refs/heads/secret", &ch)],
    );
    let r = manifest(&mirror, &[("refs/heads/main", &cv)]);
    let nb = worker_build(Some("crash-on:LF_NAV_CRASH_MARK"), 10_000);
    let mut ea = engine(Some(nb.clone()));
    let st = ea.index(&a, &t.path().join("A")).unwrap();
    let rep = nav_report(&st);
    assert_eq!(rep["by_status"]["crash"], 100, "{rep}");
    assert_eq!(rep["crash_storm"], true, "{rep}");
    let mut er = engine(Some(nb.clone()));
    er.index(&r, &t.path().join("R")).unwrap();
    let (avail_a, la) = lookups(&ea, nb.scheme());
    let (avail_r, lr) = lookups(&er, nb.scheme());
    assert!(avail_a && avail_r, "A {avail_a}, R {avail_r}");
    assert!(all_records(&lr));
    let la_visible: Lookups = la
        .into_iter()
        .filter(|(k, _)| k.1 == "refs/heads/main")
        .collect();
    assert_eq!(la_visible, lr, "a visible lookup differs between A and R");
}

/// Nav state changes only by an operator action or a successful nav
/// build of a whole base (§6.5): after an update without nav, a later
/// update with nav builds none (the generation stays unavailable, even
/// though the base has a file), and a compaction turns it back on.
#[test]
fn nav_turns_on_only_by_compaction_or_rebuild() {
    let t = tempfile::tempdir().unwrap();
    let mirror = t.path().join("seq.git");
    let steps = sequence(&mirror);
    let nb = NavBuild::in_process();
    let dir = t.path().join("ix");
    let mut on = engine(Some(nb.clone()));
    on.index(&steps[0], &dir).unwrap();
    let mut off = engine(None);
    off.update(&steps[1], &dir).unwrap();
    assert!(!lookups(&off, nb.scheme()).0, "an overlay without nav");
    let st = on.update(&steps[2], &dir).unwrap();
    assert_eq!(nav_report(&st)["written"], false, "{st:?}");
    for s in segment_dirs(&dir).iter().skip(1) {
        assert!(!s.join(NAV_FILE).exists(), "nav turned on at an update");
    }
    assert!(!lookups(&on, nb.scheme()).0);
    let st = on.compact(&steps[2], &dir).unwrap();
    assert_eq!(nav_report(&st)["written"], true);
    let (avail, l) = lookups(&on, nb.scheme());
    assert!(avail && all_records(&l));
}

/// The per-segment nav file cache (slice 3, §7.3) shares one read across
/// opens, and never decides availability for another open: the scheme is
/// checked per [`NavState`], so a cached file read under one scheme is
/// absent under another and present again under the first.
#[test]
fn the_segment_cache_never_decides_availability() {
    use lanternfish_index::nav::NavState;
    let t = tempfile::tempdir().unwrap();
    let m = lanternfish_core::fixtures::build(&t.path().join("fx")).unwrap();
    let dir = t.path().join("on");
    let nb = NavBuild::in_process();
    let mut e = engine(Some(nb.clone()));
    e.index(&m, &dir).unwrap();
    let snap = e.snapshot().unwrap();
    let g = snap.as_generation();
    let other = {
        let mut l = NavLimits::default();
        l.max_nesting += 1;
        NavBuild {
            limits: l,
            backend: ParseBackend::InProcess,
        }
        .scheme()
    };
    assert_ne!(other, nb.scheme());
    let a = NavState::open(g, nb.scheme()).unwrap();
    assert!(a.available());
    let b = NavState::open(g, other).unwrap();
    assert!(
        !b.available(),
        "a file bound under another scheme is absent"
    );
    assert_eq!(b.file_bytes(), a.file_bytes(), "the same cached file");
    let c = NavState::open(g, nb.scheme()).unwrap();
    assert!(c.available());
    // A lookup through the state equals the view's.
    let (avail, l) = lookups(&e, nb.scheme());
    assert!(avail && all_records(&l));
    // Deleting the file after the first read does not change a state
    // already open, nor one opened from the cache for the same segment.
    std::fs::remove_file(dir.join(NAV_FILE)).unwrap();
    assert!(a.available());
    assert!(NavState::open(g, nb.scheme()).unwrap().available());
    // A fresh open of the directory reads again and finds nothing.
    let fresh = lanternfish_index::snapshot::Snapshot::open(&dir, None).unwrap();
    assert!(
        !NavState::open(fresh.as_generation(), nb.scheme())
            .unwrap()
            .available()
    );
}

/// Whether `e`'s chain holds a pool infrastructure failure.
fn is_infra(e: &anyhow::Error) -> bool {
    e.chain()
        .any(|c| c.downcast_ref::<lanternfish_nav::NavInfraError>().is_some())
}

/// The eager pool start (LOW finding 5, design §18.5): with a pool that
/// cannot start, **every** nav write stalls or degrades alike, whatever
/// the content (hidden content included) asks to parse:
/// - an update of a nav-available generation fails and publishes nothing,
///   whether it adds a new parseable blob, a parseable path whose record
///   is reused, only a file with no grammar, or only a ref over a tree
///   the base already holds;
/// - a compaction of a nav-available generation, which reuses every
///   record, fails the same way;
/// - a first build is published without nav whether or not its content
///   has a parseable blob.
///
/// Before the eager start, only the first update case stalled, the
/// compaction published, and the first build without a parseable blob
/// was nav-available: the outcome told whether hidden content needed a
/// parse.
#[test]
fn a_broken_pool_fails_every_nav_write_alike() {
    let t = tempfile::tempdir().unwrap();
    let mirror = t.path().join("eager.git");
    let c0 = tree_commit(
        &mirror,
        "refs/heads/main",
        &[("a.go", GO_A), ("notes.md", TXT)],
    );
    let txt = tree_commit(
        &mirror,
        "refs/heads/h-txt",
        &[
            ("a.go", GO_A),
            ("notes.md", TXT),
            ("more.txt", b"more words\n"),
        ],
    );
    let reused = tree_commit(
        &mirror,
        "refs/heads/h-reused",
        &[("a.go", GO_A), ("notes.md", TXT), ("copy.go", GO_A)],
    );
    let new_go = tree_commit(
        &mirror,
        "refs/heads/h-new",
        &[("a.go", GO_A), ("notes.md", TXT), ("m.go", GO_M)],
    );
    let m0 = manifest(&mirror, &[("refs/heads/main", &c0)]);
    let broken = broken_build();

    let dir = t.path().join("ix");
    let mut e = engine(Some(NavBuild::in_process()));
    e.index(&m0, &dir).unwrap();
    assert!(lookups(&e, NavBuild::in_process().scheme()).0);
    let before = read(&dir.join(CURRENT_FILE));
    let cases = [
        ("new parseable blob", &new_go),
        ("reused record", &reused),
        ("no grammar", &txt),
        ("same tree", &c0),
    ];
    for (what, tip) in cases {
        let m = manifest(&mirror, &[("refs/heads/main", &c0), ("refs/heads/h", tip)]);
        let err = update::update_with_nav(
            &dir,
            &m,
            &lanternfish_core::SkipRules::LEGACY_D2,
            None,
            Some(&broken),
        )
        .expect_err(&format!("{what}: an update with a broken pool published"));
        assert!(is_infra(&err), "{what}: {err:#}");
        assert_eq!(read(&dir.join(CURRENT_FILE)), before, "{what}: published");
    }
    let err = update::compact_with_nav(
        &dir,
        &m0,
        &lanternfish_core::SkipRules::LEGACY_D2,
        None,
        Some(&broken),
    )
    .expect_err("a compaction with a broken pool published");
    assert!(is_infra(&err), "{err:#}");
    assert_eq!(
        read(&dir.join(CURRENT_FILE)),
        before,
        "compaction published"
    );
    // A working pool publishes each case (the cases are real updates).
    for (_, tip) in cases {
        let m = manifest(&mirror, &[("refs/heads/main", &c0), ("refs/heads/h", tip)]);
        e.update(&m, &dir).unwrap();
    }

    // First builds: without nav, parseable blob or not.
    let plain = tree_commit(&mirror, "refs/heads/plain", &[("notes.md", TXT)]);
    for (what, tip) in [("parseable", &c0), ("no parseable blob", &plain)] {
        let d = t.path().join(format!("first-{}", what.replace(' ', "-")));
        let st = engine(Some(broken.clone()))
            .index(&manifest(&mirror, &[("refs/heads/main", tip)]), &d)
            .unwrap();
        assert_eq!(nav_report(&st)["written"], false, "{what}: {st:?}");
        assert_eq!(nav_report(&st)["infra_error"], "Spawn", "{what}");
        assert!(!d.join(NAV_FILE).exists(), "{what}");
    }
}

/// Make `<seg>/nav.lfnav` unreadable with an error other than "not found"
/// (a directory in its place: reading it fails with EISDIR, for root
/// too). Returns the restore.
fn sabotage(seg: &Path) -> impl FnOnce() + use<> {
    let f = seg.join(NAV_FILE);
    let aside = seg.join("nav.lfnav.aside");
    std::fs::rename(&f, &aside).unwrap();
    std::fs::create_dir(&f).unwrap();
    move || {
        std::fs::remove_dir(&f).unwrap();
        std::fs::rename(&aside, &f).unwrap();
    }
}

/// A nav file I/O error is never a nav state (LOW finding 6, design
/// §18.5). With the base's `nav.lfnav` unreadable (not missing, not
/// corrupt):
/// - opening the nav state fails, and the failure is not cached: the same
///   generation (the same segment cache) opens available once the file is
///   readable again;
/// - an update and a compaction of the nav generation fail and publish
///   nothing (read as "unavailable", the update published a nav-less
///   overlay, flipping nav state at what may be a private-only publish).
#[test]
fn a_nav_read_error_fails_the_open_and_publishes_nothing() {
    use lanternfish_index::nav::NavState;
    let t = tempfile::tempdir().unwrap();
    let mirror = t.path().join("io.git");
    let steps = sequence(&mirror);
    let nb = NavBuild::in_process();
    let dir = t.path().join("ix");
    let mut e = engine(Some(nb.clone()));
    e.index(&steps[2], &dir).unwrap();
    let snap = e.snapshot().unwrap();
    let g = snap.as_generation();
    let before = read(&dir.join(CURRENT_FILE));

    let restore = sabotage(&dir);
    let err = NavState::open(g, nb.scheme()).expect_err("an I/O error read as a nav state");
    assert!(format!("{err:#}").contains(NAV_FILE), "{err:#}");
    let err = update::update_with_nav(
        &dir,
        &steps[4],
        &lanternfish_core::SkipRules::LEGACY_D2,
        None,
        Some(&nb),
    )
    .expect_err("an update published over a nav read error");
    assert!(
        format!("{err:#}").contains("nothing was published"),
        "{err:#}"
    );
    assert_eq!(read(&dir.join(CURRENT_FILE)), before, "update published");
    let err = update::compact_with_nav(
        &dir,
        &steps[2],
        &lanternfish_core::SkipRules::LEGACY_D2,
        None,
        Some(&nb),
    )
    .expect_err("a compaction published over a nav read error");
    assert!(
        format!("{err:#}").contains("nothing was published"),
        "{err:#}"
    );
    assert_eq!(
        read(&dir.join(CURRENT_FILE)),
        before,
        "compaction published"
    );
    restore();

    // Nothing was cached: the same generation now opens available.
    assert!(NavState::open(g, nb.scheme()).unwrap().available());
    let st = update::update_with_nav(
        &dir,
        &steps[4],
        &lanternfish_core::SkipRules::LEGACY_D2,
        None,
        Some(&nb),
    )
    .unwrap()
    .unwrap();
    assert_eq!(nav_report(&st)["written"], true, "{st:?}");
    let (avail, l) = lookups(&reopen_at(&dir), nb.scheme());
    assert!(avail && all_records(&l));
}

fn reopen_at(dir: &Path) -> SpikeEngine {
    let mut e = SpikeEngine::legacy_d2();
    e.open_current(dir).unwrap();
    e
}
