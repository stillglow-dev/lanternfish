//! R2 (lane index-robust): `lanternfish index` over a directory that
//! already has `CURRENT` (perhaps one a daemon serves) builds a new base
//! segment and publishes it atomically (design `serving-incremental.md`
//! §2.3), instead of deleting `CURRENT` and rewriting `.` in place under a
//! whole-build exclusive publish lock.
//!
//! Before the fix: a reader pinning the in-place base made the rebuild
//! refuse; without one, `CURRENT` was absent for the whole build and the
//! publish lock was held exclusive throughout, so a reader could neither
//! resolve the old generation nor open at all (a daemon restart in that
//! window answered 503).

mod common;

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use common::{exhaustive, query, ref_at, repo_entry, synth_repo};
use lanternfish_core::{Engine, HitKey, Manifest, Query, SearchOpts};
use lanternfish_index::generation::{Generation, SegmentCache};
use lanternfish_index::snapshot::{BASE_IN_PLACE, CURRENT_FILE, SEGMENTS_DIR, read_record};
use lanternfish_index::update::TEST_PAUSE_ENV;
use lanternfish_index::{Snapshot, SpikeEngine, manifest_fingerprint};

type Answers = Vec<Vec<(HitKey, Option<String>)>>;

struct Fx {
    _tmp: tempfile::TempDir,
    root: std::path::PathBuf,
    a: Manifest,
    pb: std::path::PathBuf,
    b: Manifest,
    qs: Vec<Query>,
    want_a: Answers,
    want_b: Answers,
}

fn answers(m: &Manifest, dir: &Path, qs: &[Query]) -> Answers {
    std::fs::create_dir_all(dir).unwrap();
    let mut e = SpikeEngine::legacy_d2();
    e.index(m, dir).unwrap();
    qs.iter().map(|q| exhaustive(&e, q)).collect()
}

fn fixture() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_owned();
    // Large enough that a debug build takes a while: the windows the
    // watcher looks into are the build itself.
    let synth = synth_repo(&root.join("synth.git"), 21, 1500, 4, 200, 2);
    let c = |i: usize| &synth.commits[i];
    let last = *synth.main.last().unwrap();
    let mk = |refs: Vec<(&str, usize)>| {
        let mut m = Manifest {
            format_version: 1,
            tier: "cli".into(),
            repos: vec![repo_entry(
                "synth/one",
                &synth.dir,
                refs.into_iter().map(|(n, i)| ref_at(n, c(i))).collect(),
            )],
        };
        m.sort();
        m
    };
    let a = mk(vec![("refs/heads/main", synth.main[0])]);
    let b = mk(vec![
        ("refs/heads/main", last),
        ("refs/heads/side", last + 1),
    ]);
    let pb = root.join("b.json");
    b.save(&pb).unwrap();
    let qs: Vec<Query> = [
        ("TOKEN_7", false, true),
        ("^line (alpha|beta) ", true, true),
    ]
    .iter()
    .enumerate()
    .map(|(i, (p, re, cs))| query(&format!("Q{i}"), p, *re, *cs, None))
    .collect();
    let want_a = answers(&a, &root.join("fresh-a"), &qs);
    let want_b = answers(&b, &root.join("fresh-b"), &qs);
    assert_ne!(want_a, want_b, "the fixture must tell A from B");
    Fx {
        _tmp: tmp,
        root,
        a,
        pb,
        b,
        qs,
        want_a,
        want_b,
    }
}

fn cli_index(manifest: &Path, dir: &Path, pause_ms: u64) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_lanternfish"));
    c.args(["index", "--manifest"])
        .arg(manifest)
        .arg("--index-dir")
        .arg(dir)
        // The in-process engines here build under LEGACY_D2; the CLI's
        // default is the daemon's 2 MiB (D42).
        .args(["--max-content-bytes", "1048576"])
        .env(TEST_PAUSE_ENV, pause_ms.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    c
}

fn search_all(s: &Snapshot, qs: &[Query]) -> Answers {
    qs.iter()
        .map(|q| {
            let r = s.search(q, &SearchOpts::exhaustive()).unwrap();
            assert!(r.complete, "{}: incomplete", q.id);
            let mut v: Vec<(HitKey, Option<String>)> = r
                .hits
                .iter()
                .map(|h| (h.key(), h.line_text.clone()))
                .collect();
            v.sort();
            v
        })
        .collect()
}

/// What the watcher saw while the CLI ran.
#[derive(Default)]
struct Seen {
    polls: AtomicUsize,
    current_absent: AtomicUsize,
    open_failed: AtomicUsize,
    first_error: std::sync::Mutex<Option<String>>,
}

/// Run `lanternfish index` over `dir` (which has `CURRENT` for A) to B,
/// while a watcher thread checks that `CURRENT` is always there and that a
/// fresh pinned open always succeeds and answers A or B exactly, and while
/// `reader` (if any) answers A exactly and completely throughout.
/// With `pin_watch`, the watcher's opens pin what they resolve (as a
/// server does); without, they open unpinned (an operator's `inspect`),
/// so that no reader pin is ever held on the in-place base.
fn rebuild_under_watch(
    fx: &Fx,
    dir: &Path,
    reader: Option<&Snapshot>,
    pin_watch: bool,
) -> std::process::Output {
    let stop = Arc::new(AtomicBool::new(false));
    let seen = Arc::new(Seen::default());
    let watcher = {
        let (stop, seen, dir) = (stop.clone(), seen.clone(), dir.to_owned());
        let qs = fx.qs.clone();
        let (fa, fb) = (manifest_fingerprint(&fx.a), manifest_fingerprint(&fx.b));
        let (want_a, want_b) = (fx.want_a.clone(), fx.want_b.clone());
        std::thread::spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                seen.polls.fetch_add(1, Ordering::SeqCst);
                if !dir.join(CURRENT_FILE).exists() {
                    seen.current_absent.fetch_add(1, Ordering::SeqCst);
                }
                let opened = if pin_watch {
                    Snapshot::open_pinned(&dir)
                } else {
                    Snapshot::open(&dir, None)
                };
                match opened {
                    Ok(s) => {
                        let fp = s.manifest_fingerprint().to_owned();
                        let got = search_all(&s, &qs);
                        assert!(
                            (fp == fa && got == want_a) || (fp == fb && got == want_b),
                            "a fresh open answered neither A nor B exactly"
                        );
                    }
                    Err(e) => {
                        seen.open_failed.fetch_add(1, Ordering::SeqCst);
                        seen.first_error
                            .lock()
                            .unwrap()
                            .get_or_insert_with(|| format!("{e:#}"));
                    }
                }
            }
        })
    };
    let mut child = cli_index(&fx.pb, dir, 150).spawn().unwrap();
    let mut reads = 0;
    let status = loop {
        if let Some(r) = reader {
            assert_eq!(search_all(r, &fx.qs), fx.want_a, "the pinned reader");
            reads += 1;
        }
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    let mut stderr = String::new();
    use std::io::Read;
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    stop.store(true, Ordering::SeqCst);
    watcher.join().expect("the watcher saw a wrong answer");
    let polls = seen.polls.load(Ordering::SeqCst);
    eprintln!("watcher: {polls} polls; pinned reader: {reads} answers");
    assert!(
        polls > 3,
        "the watcher must look into the build ({polls} polls)"
    );
    assert_eq!(
        seen.current_absent.load(Ordering::SeqCst),
        0,
        "CURRENT was absent during the rebuild"
    );
    assert_eq!(
        seen.open_failed.load(Ordering::SeqCst),
        0,
        "a fresh reader could not open during the rebuild: {:?}",
        seen.first_error.lock().unwrap()
    );
    std::process::Output {
        status,
        stdout: Vec::new(),
        stderr: stderr.into_bytes(),
    }
}

fn assert_serves_b(fx: &Fx, dir: &Path) {
    let rec = read_record(dir).unwrap().unwrap();
    assert_eq!(rec.manifest_fingerprint, manifest_fingerprint(&fx.b));
    assert!(rec.base.dir.starts_with(SEGMENTS_DIR), "{}", rec.base.dir);
    assert!(rec.overlay.is_none());
    let s = Snapshot::open_pinned(dir).unwrap();
    s.verify_content().unwrap();
    assert_eq!(search_all(&s, &fx.qs), fx.want_b);
}

/// A reader pins the served in-place base: the CLI rebuild still runs,
/// the reader keeps answering the old generation exactly and completely,
/// `CURRENT` is never absent, fresh readers always open, and the old
/// in-place files are collected once the reader lets go.
#[test]
fn cli_index_next_to_a_pinned_reader_publishes_atomically() {
    let fx = fixture();
    let dir = fx.root.join("index");
    std::fs::create_dir_all(&dir).unwrap();
    SpikeEngine::legacy_d2().index(&fx.a, &dir).unwrap();
    assert_eq!(read_record(&dir).unwrap().unwrap().base.dir, BASE_IN_PLACE);
    let reader = Snapshot::open_pinned(&dir).unwrap();
    let out = rebuild_under_watch(&fx, &dir, Some(&reader), true);
    assert!(
        out.status.success(),
        "the rebuild must not be refused: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_serves_b(&fx, &dir);
    // The pinned in-place base is still there and still answers A.
    assert!(dir.join(lanternfish_index::format::INDEX_FILE).exists());
    assert_eq!(search_all(&reader, &fx.qs), fx.want_a);
    drop(reader);
    // The next writer collects it.
    SpikeEngine::legacy_d2().update(&fx.b, &dir).unwrap();
    assert!(!dir.join(lanternfish_index::format::INDEX_FILE).exists());
    assert!(!dir.join(lanternfish_index::format::CONTENT_FILE).exists());
}

/// Without any reader pin (the watcher opens unpinned): the same, and
/// the old base is collected at once.
#[test]
fn cli_index_over_current_never_removes_it() {
    let fx = fixture();
    let dir = fx.root.join("index");
    std::fs::create_dir_all(&dir).unwrap();
    SpikeEngine::legacy_d2().index(&fx.a, &dir).unwrap();
    let out = rebuild_under_watch(&fx, &dir, None, false);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_serves_b(&fx, &dir);
    assert!(!dir.join(lanternfish_index::format::INDEX_FILE).exists());
    // And again over a segment base (the second rebuild).
    let out = cli_index(&fx.pb, &dir, 0).output().unwrap();
    assert!(out.status.success());
    assert_serves_b(&fx, &dir);
    let segs: Vec<String> = std::fs::read_dir(dir.join(SEGMENTS_DIR))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(segs.len(), 1, "one base segment left: {segs:?}");
}

/// Another writer (a daemon's update) holds the writer lock: the CLI is
/// refused with a clear error and changes nothing.
#[test]
fn cli_index_during_another_writer_is_refused() {
    let fx = fixture();
    let dir = fx.root.join("index");
    std::fs::create_dir_all(&dir).unwrap();
    SpikeEngine::legacy_d2().index(&fx.a, &dir).unwrap();
    let before = std::fs::read(dir.join(CURRENT_FILE)).unwrap();
    let w = lanternfish_index::locks::writer_lock(&dir, "a daemon update").unwrap();
    let out = cli_index(&fx.pb, &dir, 0).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("another writer"), "{err}");
    assert_eq!(std::fs::read(dir.join(CURRENT_FILE)).unwrap(), before);
    drop(w);
}

/// A `CURRENT` that cannot be decoded is never treated as absent (the old
/// code deleted it and rebuilt in place): the CLI refuses and leaves it.
#[test]
fn cli_index_over_an_unreadable_current_refuses() {
    let fx = fixture();
    let dir = fx.root.join("index");
    std::fs::create_dir_all(&dir).unwrap();
    SpikeEngine::legacy_d2().index(&fx.a, &dir).unwrap();
    std::fs::write(dir.join(CURRENT_FILE), b"{ not json").unwrap();
    let out = cli_index(&fx.pb, &dir, 0).output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("CURRENT exists but cannot be read"), "{err}");
    assert_eq!(
        std::fs::read(dir.join(CURRENT_FILE)).unwrap(),
        b"{ not json"
    );
    // The library entry point refuses alike.
    let mut e = SpikeEngine::legacy_d2();
    assert!(e.index(&fx.b, &dir).is_err());
    let _ = Generation::open_current(&dir, &SegmentCache::new()).unwrap_err();
}
