//! The rg backend and its checkouts on the fixtures (design alt-backends
//! §11.3, §11.5, §11.7, §11.8).
//!
//! - **Checkouts**: the files written for every fixture ref are exactly the
//!   `Index` occurrences of the walk (the I4 precondition), byte for byte.
//! - **I4**: `search_code` on the rg backend equals the lanternfish engine
//!   on the whole battery (modes, k, `per_repo_limit`, scopes, refs, D8
//!   strings), with no exception.
//! - **I2** and the catalog-only guard, `explain_query`'s rg fields.
//! - **Honest completeness** with stub rg scripts: errors naming a path,
//!   a bare exit 2, a slow ref past the deadline, the line cap, the path
//!   guard, a pattern rg refuses.
//! - **Checkout safety** on a crafted repo: case and directory-component
//!   collisions (on a case-insensitive filesystem), symlinks, gitlinks, an
//!   oversized file, a late NUL, a mirror ref moved off its pin.

#[path = "support/alt.rs"]
mod alt;
#[path = "support/cached.rs"]
mod cached;
#[path = "support/fixture_dir.rs"]
mod dirs;
use dirs::fixture_dir;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use alt::{alt_core, call, fixture, native_core, nav_battery, search_battery};
use lanternfish_core::{Engine, Manifest, RefEntry, RepoEntry, walk_manifest};
use lanternfish_index::SpikeEngine;
use lanternfish_server::alt::AltBackend;
use lanternfish_server::alt::checkouts::{BuildOpts, RefSelection, Sidecar, build, ref_dir_name};
use lanternfish_server::alt::rg::{RgBackend, rg_binary};
use lanternfish_server::core::Core;
use lanternfish_server::snapshot::{IndexSnapshot, SpikeSnapshot};
use serde_json::{Value, json};

fn opts(out: &Path) -> BuildOpts {
    BuildOpts {
        out: out.to_path_buf(),
        refs: RefSelection::All,
        repos: None,
        min_free_bytes: 0,
        start_check_percent: 100,
        dry_run: false,
        rg: rg_binary(),
        rules: lanternfish_core::SkipRules::LEGACY_D2,
    }
}

/// The fixture checkouts (once per test binary).
fn checkouts() -> &'static PathBuf {
    static C: OnceLock<PathBuf> = OnceLock::new();
    C.get_or_init(|| {
        let f = fixture();
        let out = f.root.join("checkouts");
        build(&f.manifest, &opts(&out)).unwrap();
        out
    })
}

fn rg_core_with(
    rg: PathBuf,
    tune: impl FnOnce(&mut RgBackend),
    deadline: Option<Duration>,
) -> (Core, Arc<std::sync::atomic::AtomicU64>) {
    let f = fixture();
    let mut b = RgBackend::open_with(checkouts(), f.snap.as_ref(), rg).unwrap();
    tune(&mut b);
    let mut a = AltBackend::new(Arc::new(b));
    if let Some(d) = deadline {
        a.deadline = d;
    }
    alt_core(&f.snap, a)
}

fn rg_core() -> (Core, Arc<std::sync::atomic::AtomicU64>) {
    rg_core_with(rg_binary(), |_| {}, None)
}

/// `(reason, repo, ref)` of every skipped entry.
/// `(reason, repo, ref)` of every skipped entry but the path-only counts
/// every path-less answer carries, on every arm (R114 stage B).
fn skipped(v: &Value) -> Vec<(String, String, String)> {
    v["ok"]["skipped"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|s| {
                    !lanternfish_server::meta::is_path_only(s["reason"].as_str().unwrap_or(""))
                })
                .map(|s| {
                    (
                        s["reason"].as_str().unwrap_or("").to_string(),
                        s["scope"]["repo"].as_str().unwrap_or("").to_string(),
                        s["scope"]["ref"].as_str().unwrap_or("").to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn files_under(root: &Path) -> BTreeMap<String, Vec<u8>> {
    fn go(base: &Path, d: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(d).unwrap() {
            let e = e.unwrap();
            let t = e.file_type().unwrap();
            assert!(!t.is_symlink(), "symlink {:?}", e.path());
            if t.is_dir() {
                go(base, &e.path(), out);
            } else {
                let rel = e
                    .path()
                    .strip_prefix(base)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_string();
                out.insert(rel, std::fs::read(e.path()).unwrap());
            }
        }
    }
    let mut out = BTreeMap::new();
    go(root, root, &mut out);
    out
}

/// What the walk calls searchable, per `(repo, ref)`: path -> bytes.
fn walk_truth(m: &Manifest) -> BTreeMap<(String, String), BTreeMap<String, Vec<u8>>> {
    let mut blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let mut out: BTreeMap<(String, String), BTreeMap<String, String>> = BTreeMap::new();
    walk_manifest(m, &lanternfish_core::SkipRules::LEGACY_D2, |it| {
        if let Some(c) = it.content {
            blobs.insert(it.occ.blob.to_string(), c.to_vec());
        }
        if it.verdict.is_indexed() {
            out.entry((it.occ.repo_id.clone(), it.occ.ref_name.clone()))
                .or_default()
                .insert(it.occ.path.clone(), it.occ.blob.to_string());
        }
        Ok(())
    })
    .unwrap();
    out.into_iter()
        .map(|(k, v)| {
            (
                k,
                v.into_iter().map(|(p, b)| (p, blobs[&b].clone())).collect(),
            )
        })
        .collect()
}

#[test]
fn checkouts_hold_exactly_the_searchable_files() {
    let f = fixture();
    let dir = checkouts();
    let sc = Sidecar::load(dir).unwrap();
    let truth = walk_truth(&f.manifest);
    assert_eq!(sc.refs.len(), f.manifest.ref_count());
    assert!(sc.refs_not_materialized.is_empty());
    for r in &sc.refs {
        assert!(r.collisions.is_empty(), "fixture collision {r:?}");
        assert_eq!(r.dir, format!("r/{}", ref_dir_name(&r.repo, &r.ref_name)));
        let got = files_under(&dir.join(&r.dir));
        let want = truth
            .get(&(r.repo.clone(), r.ref_name.clone()))
            .cloned()
            .unwrap_or_default();
        assert_eq!(
            got.keys().collect::<Vec<_>>(),
            want.keys().collect::<Vec<_>>(),
            "{}@{}",
            r.repo,
            r.ref_name
        );
        assert_eq!(got, want, "bytes of {}@{}", r.repo, r.ref_name);
        assert_eq!(r.files as usize, got.len());
    }
    // The late-NUL file is searchable and written; the binary is not.
    let edge = sc
        .refs
        .iter()
        .find(|r| r.repo == "fixtures/edge" && r.ref_name == "refs/heads/main")
        .unwrap();
    let root = dir.join(&edge.dir);
    assert!(root.join("late_nul.txt").exists());
    assert!(!root.join("binary.bin").exists());
}

#[test]
fn rg_equals_lanternfish_on_the_battery() {
    let f = fixture();
    let native = native_core(&f.snap);
    let (rg, counter) = rg_core();
    let battery = search_battery();
    let (mut ok, mut k_limit, mut repo_cap) = (0, 0, 0);
    for a in &battery {
        let n = call(&native, "search_code", a);
        let r = call(&rg, "search_code", a);
        assert_eq!(n, r, "request {a}");
        ok += usize::from(n.get("ok").is_some());
        let s = n.to_string();
        k_limit += usize::from(s.contains("\"k_limit\""));
        repo_cap += usize::from(s.contains("\"repo_cap\""));
    }
    assert!(ok > battery.len() / 2, "most requests succeed ({ok})");
    assert!(
        k_limit > 10 && repo_cap > 10,
        "k_limit {k_limit}, repo_cap {repo_cap}"
    );
    assert_eq!(
        counter.load(Ordering::Relaxed),
        0,
        "rg core reached the engine"
    );
}

#[test]
fn early_stop_keeps_k_limit_exact() {
    // One worker: refs run strictly in canonical order, so the early stop
    // happens (and must still give the native answer).
    let f = fixture();
    let native = native_core(&f.snap);
    let (rg, _) = rg_core_with(rg_binary(), |b| b.set_procs(1), None);
    for k in [1, 2, 5, 8] {
        for q in ["e", "func", "package"] {
            let a = json!({"query": q, "k": k, "refs": ["refs/**"]});
            assert_eq!(
                call(&native, "search_code", &a),
                call(&rg, "search_code", &a),
                "{a}"
            );
        }
    }
    // It does stop: k = 1 over all ten refs runs rg on fewer refs.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let log = dir.path().join("runs.log");
    let s = stub(
        dir.path(),
        "rg-log",
        &format!(
            "echo \"$PWD\" >> {}\nexec {} \"$@\"",
            log.display(),
            rg_binary().display()
        ),
    );
    let (rg, _) = rg_core_with(s, |b| b.set_procs(1), None);
    let a = json!({"query": "func", "k": 1, "refs": ["refs/**"]});
    assert_eq!(
        call(&native, "search_code", &a),
        call(&rg, "search_code", &a)
    );
    let runs = std::fs::read_to_string(&log).unwrap().lines().count();
    assert!(runs < 10, "{runs} runs for k = 1");
    let a = json!({"query": "func", "k": null, "refs": ["refs/**"]});
    std::fs::remove_file(&log).unwrap();
    call(&rg, "search_code", &a);
    let runs = std::fs::read_to_string(&log).unwrap().lines().count();
    assert_eq!(runs, 10, "exhaustive runs every ref");
}

#[test]
fn navigation_and_explain() {
    let f = fixture();
    let native = native_core(&f.snap);
    let (rg, counter) = rg_core();
    for (tool, a) in nav_battery(&f.manifest) {
        assert_eq!(call(&native, tool, &a), call(&rg, tool, &a), "{tool} {a}");
    }
    let e = call(
        &rg,
        "explain_query",
        &json!({"query": "func", "refs": ["refs/**"]}),
    );
    // The plan is operator-only (thesis-test §17.2).
    assert!(e["ok"]["results"].get("backend").is_none(), "{e}");
    let b = serde_json::to_value(alt::plan(
        &rg,
        &json!({"query": "func", "refs": ["refs/**"]}),
    ))
    .unwrap();
    let b = &b;
    assert_eq!(b["name"], "rg", "{e}");
    assert_eq!(b["roots"], 10);
    assert!(b["bytes"].as_u64().unwrap() > 1_000_000);
    assert!(b["version"].as_str().unwrap().starts_with("ripgrep"));
    assert!(
        b["argv"]
            .as_array()
            .unwrap()
            .contains(&json!("--no-config"))
    );
    assert!(b.get("query").is_none() && b.get("pin").is_none());
    assert!(e["ok"]["results"].get("candidates").is_none());
    assert_eq!(counter.load(Ordering::Relaxed), 0);
}

// ------------------------------------------------------------ stub rg

/// A stub rg script: `--version` answers, `body` runs before the real rg
/// (which gets `"$@"` unless `body` exits).
fn stub(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    let real = rg_binary();
    std::fs::write(
        &p,
        format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then exec {} --version; fi\n{body}\n",
            real.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[test]
fn rg_errors_naming_a_path_are_backend_error_for_that_ref() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let real = rg_binary();
    let vendorer = ref_dir_name("fixtures/vendorer", "refs/heads/trunk");
    let s = stub(
        dir.path(),
        "rg-path-err",
        &format!(
            "{} \"$@\"; c=$?\ncase \"$PWD\" in *{vendorer}) echo 'rg: ./x/y: Permission denied (os error 13)' >&2; exit 2;; esac\nexit $c",
            real.display()
        ),
    );
    let (core, _) = rg_core_with(s, |_| {}, None);
    let r = call(
        &core,
        "search_code",
        &json!({"query": "func", "k": null, "refs": ["refs/**"]}),
    );
    let sk = skipped(&r);
    assert_eq!(
        sk,
        vec![(
            "backend_error".into(),
            "fixtures/vendorer".into(),
            "refs/heads/trunk".into()
        )],
        "{r}"
    );
    assert_eq!(r["ok"]["complete"], false);
    assert_eq!(r["ok"]["truncation_reason"]["kind"], "budget");
    // The rest of the answer stands.
    let native = native_core(&fixture().snap);
    let n = call(
        &native,
        "search_code",
        &json!({"query": "func", "k": null, "refs": ["refs/**"]}),
    );
    assert_eq!(r["ok"]["results"], n["ok"]["results"]);
}

#[test]
fn bare_exit_2_is_internal() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stub(dir.path(), "rg-exit2", "exit 2");
    let (core, _) = rg_core_with(s, |_| {}, None);
    let r = call(&core, "search_code", &json!({"query": "func"}));
    assert_eq!(r["err"]["error"]["code"], "internal", "{r}");
    let dir2 = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stub(dir2.path(), "rg-noise", "echo 'something odd' >&2; exit 1");
    let (core, _) = rg_core_with(s, |_| {}, None);
    let r = call(&core, "search_code", &json!({"query": "func"}));
    assert_eq!(r["err"]["error"]["code"], "internal", "{r}");
}

#[test]
fn a_slow_ref_past_the_deadline_is_budget_and_earlier_refs_stay_exact() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let real = rg_binary();
    // Canonical order: alpha (5 refs), alpha-fork (3), edge, vendorer.
    let slow = ref_dir_name("fixtures/alpha-fork", "refs/heads/main");
    let s = stub(
        dir.path(),
        "rg-slow",
        &format!(
            "case \"$PWD\" in *{slow}) exec sleep 30;; esac\nexec {} \"$@\"",
            real.display()
        ),
    );
    let (core, _) = rg_core_with(s, |b| b.set_procs(1), Some(Duration::from_secs(1)));
    let a = json!({"query": "func", "k": 1000, "refs": ["refs/**"]});
    let t = std::time::Instant::now();
    let r = call(&core, "search_code", &a);
    assert!(
        t.elapsed() < Duration::from_secs(20),
        "the slow rg was not killed"
    );
    let sk = skipped(&r);
    let budget: BTreeSet<(String, String)> = sk
        .iter()
        .filter(|s| s.0 == "budget")
        .map(|s| (s.1.clone(), s.2.clone()))
        .collect();
    let want: BTreeSet<(String, String)> = [
        ("fixtures/alpha-fork", "refs/heads/main"),
        ("fixtures/alpha-fork", "refs/heads/release-1.0"),
        ("fixtures/alpha-fork", "refs/tags/v1.0"),
        ("fixtures/edge", "refs/heads/main"),
        ("fixtures/vendorer", "refs/heads/trunk"),
    ]
    .iter()
    .map(|(a, b)| (a.to_string(), b.to_string()))
    .collect();
    assert_eq!(budget, want, "{r}");
    assert_eq!(r["ok"]["complete"], false);
    assert_eq!(r["ok"]["truncation_reason"]["kind"], "budget");
    // alpha's refs are exact: their rows equal the native rows.
    let native = native_core(&fixture().snap);
    let n = call(&native, "search_code", &a);
    let rows = |v: &Value| -> Vec<Value> {
        v["ok"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|m| m["repo"] == "fixtures/alpha")
            .cloned()
            .collect()
    };
    assert!(!rows(&n).is_empty());
    assert_eq!(rows(&r), rows(&n));
}

#[test]
fn the_line_cap_is_budget() {
    let (core, _) = rg_core_with(rg_binary(), |b| b.set_max_lines(3), None);
    let r = call(
        &core,
        "search_code",
        &json!({"query": "e", "k": null, "refs": ["refs/**"]}),
    );
    assert_eq!(r["ok"]["complete"], false, "{r}");
    assert!(skipped(&r).iter().any(|s| s.0 == "budget"), "{r}");
}

/// A path predicate narrows rg to the files that pass it: lines in other
/// files never count against the line cap (review finding: `scope.path`
/// on a big ref used to hit the cap or the deadline).
#[test]
fn a_path_predicate_narrows_the_runs() {
    let native = native_core(&fixture().snap);
    let wide = json!({"query": "e", "k": null, "refs": ["refs/**"]});
    let n = call(&native, "search_code", &wide);
    // Lines of "e" per path, over every ref.
    let mut per_path: BTreeMap<String, usize> = BTreeMap::new();
    let mut total = 0;
    for m in n["ok"]["results"].as_array().unwrap() {
        let c = m["lines"].as_array().map_or(1, Vec::len);
        *per_path
            .entry(m["path"].as_str().unwrap().to_string())
            .or_default() += c;
        total += c;
    }
    let (path, lines) = per_path
        .iter()
        .filter(|(_, c)| **c <= 3)
        .max_by_key(|(_, c)| **c)
        .expect("a path with at most 3 matching lines");
    assert!(total > 3 + lines, "the cap must bind without the narrowing");
    let (core, _) = rg_core_with(rg_binary(), |b| b.set_max_lines(3), None);
    let narrow = json!({"query": "e", "k": null, "refs": ["refs/**"], "scope": {"path": path}});
    let r = call(&core, "search_code", &narrow);
    assert_eq!(
        r,
        call(&native, "search_code", &narrow),
        "{path} ({lines} lines)"
    );
    assert_eq!(r["ok"]["complete"], true, "{r}");
    // A predicate no file passes runs no rg and finds nothing.
    let none =
        json!({"query": "e", "k": null, "refs": ["refs/**"], "scope": {"path": "no/such/dir/**"}});
    assert_eq!(
        call(&core, "search_code", &none),
        call(&native, "search_code", &none)
    );
}

#[test]
fn a_pattern_rg_refuses_is_invalid_query() {
    // rg's own refusal (e.g. its regex size limits): invalid_query, never
    // an empty answer.
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let s = stub(
        dir.path(),
        "rg-refuse",
        "echo 'rg: regex parse error:' >&2; echo '    compiled regex exceeds size limit' >&2; exit 2",
    );
    let (core, _) = rg_core_with(s, |_| {}, None);
    let r = call(&core, "search_code", &json!({"query": "func"}));
    assert_eq!(r["err"]["error"]["code"], "invalid_query", "{r}");
    assert!(
        r["err"]["error"]["detail"] == "this pattern cannot be run",
        "{r}"
    );
}

#[test]
fn the_path_guard_drops_planted_files() {
    let f = fixture();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let out = dir.path().join("co");
    build(&f.manifest, &opts(&out)).unwrap();
    let vend = out
        .join("r")
        .join(ref_dir_name("fixtures/vendorer", "refs/heads/trunk"));
    std::fs::write(vend.join("planted.go"), "func planted() {}\n").unwrap();
    let b = RgBackend::open(&out, f.snap.as_ref()).unwrap();
    let (core, _) = alt_core(&f.snap, AltBackend::new(Arc::new(b)));
    let r = call(
        &core,
        "search_code",
        &json!({"query": "planted", "k": null, "refs": ["refs/**"]}),
    );
    assert!(!r.to_string().contains("planted.go"), "{r}");
    assert_eq!(
        skipped(&r),
        vec![(
            "backend_error".into(),
            "fixtures/vendorer".into(),
            "refs/heads/trunk".into()
        )],
        "{r}"
    );
}

#[test]
fn startup_refuses_foreign_or_drifted_checkouts() {
    let f = fixture();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let out = dir.path().join("co");
    build(&f.manifest, &opts(&out)).unwrap();
    let p = out.join("checkouts.json");
    let good = std::fs::read_to_string(&p).unwrap();
    let mut sc: Sidecar = serde_json::from_str(&good).unwrap();
    sc.refs[0].commit = "0".repeat(40);
    std::fs::write(&p, serde_json::to_vec(&sc).unwrap()).unwrap();
    let e = RgBackend::open(&out, f.snap.as_ref()).unwrap_err();
    assert!(format!("{e:#}").contains("pins"), "{e:#}");
    let mut sc: Sidecar = serde_json::from_str(&good).unwrap();
    sc.manifest_fingerprint = "x".into();
    std::fs::write(&p, serde_json::to_vec(&sc).unwrap()).unwrap();
    let e = RgBackend::open(&out, f.snap.as_ref()).unwrap_err();
    assert!(format!("{e:#}").contains("another manifest"), "{e:#}");
    let mut sc: Sidecar = serde_json::from_str(&good).unwrap();
    sc.skip_rules = "x".into();
    std::fs::write(&p, serde_json::to_vec(&sc).unwrap()).unwrap();
    assert!(RgBackend::open(&out, f.snap.as_ref()).is_err());
    // A ref without a checkout is ref_not_indexed, not drift.
    let mut sc: Sidecar = serde_json::from_str(&good).unwrap();
    let gone = sc.refs.pop().unwrap();
    std::fs::write(&p, serde_json::to_vec(&sc).unwrap()).unwrap();
    let b = RgBackend::open(&out, f.snap.as_ref()).unwrap();
    assert_eq!(b.missing_refs().len(), 1);
    let (core, _) = alt_core(&f.snap, AltBackend::new(Arc::new(b)));
    let r = call(
        &core,
        "search_code",
        &json!({"query": "func", "k": null, "refs": ["refs/**"]}),
    );
    assert_eq!(
        skipped(&r),
        vec![("ref_not_indexed".into(), gone.repo, gone.ref_name)],
        "{r}"
    );
    assert_eq!(r["ok"]["complete"], false);
}

#[test]
fn default_refs_only_leave_the_rest_not_indexed() {
    let f = fixture();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let out = dir.path().join("co");
    let mut o = opts(&out);
    o.refs = RefSelection::Default;
    let rep = build(&f.manifest, &o).unwrap();
    assert_eq!(rep.refs, f.manifest.repos.len());
    let sc = Sidecar::load(&out).unwrap();
    assert_eq!(
        sc.refs_not_materialized.len(),
        f.manifest.ref_count() - f.manifest.repos.len()
    );
    let b = RgBackend::open(&out, f.snap.as_ref()).unwrap();
    let (core, _) = alt_core(&f.snap, AltBackend::new(Arc::new(b)));
    // Default branches only: equal to native.
    let native = native_core(&f.snap);
    let a = json!({"query": "func", "k": null});
    assert_eq!(
        call(&native, "search_code", &a),
        call(&core, "search_code", &a)
    );
    let r = call(
        &core,
        "search_code",
        &json!({"query": "func", "k": null, "refs": ["refs/**"]}),
    );
    assert!(skipped(&r).iter().all(|s| s.0 == "ref_not_indexed"));
    assert_eq!(skipped(&r).len(), sc.refs_not_materialized.len());
}

#[test]
fn dry_run_writes_nothing() {
    let f = fixture();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let out = dir.path().join("co");
    let mut o = opts(&out);
    o.dry_run = true;
    let rep = build(&f.manifest, &o).unwrap();
    assert!(rep.estimate_bytes > 1_000_000);
    assert!(!out.exists());
    // A floor no disk can meet refuses the run before writing.
    let mut o = opts(&out);
    o.min_free_bytes = u64::MAX;
    let e = build(&f.manifest, &o).unwrap_err();
    assert!(format!("{e:#}").contains("refusing"), "{e:#}");
    assert!(std::fs::read_dir(&out).map_or(true, |mut d| d.next().is_none()));
}

/// `--start-check-percent` scales only the start check's expectation: it
/// rounds up, never disables the floor, and refuses 0 or more than 100.
#[test]
fn start_check_percent_scales_the_estimate_not_the_floor() {
    use lanternfish_server::alt::checkouts::start_check_bytes;
    assert_eq!(start_check_bytes(1000, 100), 1000);
    assert_eq!(start_check_bytes(1000, 37), 370);
    assert_eq!(start_check_bytes(1001, 37), 371);
    assert_eq!(start_check_bytes(1, 1), 1);
    assert_eq!(start_check_bytes(u64::MAX, 100), u64::MAX);
    let f = fixture();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let out = dir.path().join("co");
    for pct in [0u8, 101] {
        let mut o = opts(&out);
        o.start_check_percent = pct;
        let e = build(&f.manifest, &o).unwrap_err();
        assert!(format!("{e:#}").contains("start_check_percent"), "{e:#}");
    }
    let mut o = opts(&out);
    o.start_check_percent = 1;
    o.min_free_bytes = u64::MAX;
    let e = build(&f.manifest, &o).unwrap_err();
    assert!(format!("{e:#}").contains("1% of it checked"), "{e:#}");
    assert!(std::fs::read_dir(&out).map_or(true, |mut d| d.next().is_none()));
}

// ------------------------------------------------------- crafted repo

fn git(dir: &Path, args: &[&str], input: Option<&[u8]>) -> String {
    use std::io::Write;
    let mut c = lanternfish_core::git::git_cmd(dir);
    c.args(["-c", "user.name=t", "-c", "user.email=t@example.test"]);
    c.args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut ch = c.spawn().unwrap();
    if let Some(i) = input {
        ch.stdin.take().unwrap().write_all(i).unwrap();
    }
    let o = ch.wait_with_output().unwrap();
    assert!(
        o.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout).unwrap().trim().to_string()
}

fn blob(dir: &Path, data: &[u8]) -> String {
    git(dir, &["hash-object", "-w", "--stdin"], Some(data))
}

fn tree(dir: &Path, entries: &[(&str, &str, &str, &str)]) -> String {
    let mut s = String::new();
    for (mode, ty, oid, name) in entries {
        s.push_str(&format!("{mode} {ty} {oid}\t{name}\n"));
    }
    git(dir, &["mktree"], Some(s.as_bytes()))
}

struct Crafted {
    _dir: tempfile::TempDir,
    root: PathBuf,
    manifest: Manifest,
    git_dir: PathBuf,
}

/// A text whose bytes are not all UTF-8.
const LATIN: &[u8] = b"plain\ncaf\xe9 ALTERED_MARKER\n";

fn crafted() -> Crafted {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let root = dir.path().to_path_buf();
    let g = root.join("crafted.git");
    let mut c = lanternfish_core::git::hardened_git();
    let st = c.args(["init", "--bare", "-q"]).arg(&g).status().unwrap();
    assert!(st.success());
    let mut late = vec![b'a'; 9000];
    late.extend_from_slice(b"\0 COLLIDE_MARKER late\n");
    let big = vec![b'x'; 1024 * 1024 + 1];
    let a = blob(&g, b"COLLIDE_MARKER upper a\n");
    let b = blob(&g, b"COLLIDE_MARKER lower b\n");
    let up = blob(&g, b"COLLIDE_MARKER README\n");
    let low = blob(&g, b"COLLIDE_MARKER readme\n");
    let link = blob(&g, b"README");
    let late = blob(&g, &late);
    let big = blob(&g, &big);
    let back = blob(&g, b"COLLIDE_MARKER backslash\n");
    let latin = blob(&g, LATIN);
    let foo_up = tree(&g, &[("100644", "blob", &a, "a")]);
    let foo_low = tree(&g, &[("100644", "blob", &b, "b")]);
    let dotgit = blob(&g, b"COLLIDE_MARKER dotgit\n");
    let dotgit = tree(&g, &[("100644", "blob", &dotgit, "x")]);
    let commit_for_link = "1111111111111111111111111111111111111111";
    let t = tree(
        &g,
        &[
            ("040000", "tree", &dotgit, ".GIT"),
            ("040000", "tree", &foo_up, "Foo"),
            ("100644", "blob", &up, "README"),
            ("100644", "blob", &back, "back\\slash.txt"),
            ("100644", "blob", &big, "big.txt"),
            ("040000", "tree", &foo_low, "foo"),
            ("100644", "blob", &late, "late.txt"),
            ("100644", "blob", &latin, "latin.txt"),
            ("120000", "blob", &link, "link"),
            ("100644", "blob", &low, "readme"),
            ("160000", "commit", commit_for_link, "sub"),
        ],
    );
    let commit = git(&g, &["commit-tree", &t, "-m", "crafted"], None);
    git(&g, &["update-ref", "refs/heads/main", &commit], None);
    let manifest = Manifest {
        format_version: 1,
        tier: "fixtures".into(),
        repos: vec![RepoEntry {
            repo_id: "crafted/one".into(),
            host: "example.test".into(),
            clone_url: "https://example.test/crafted/one.git".into(),
            mirror_path: g.clone(),
            hash_algo: Default::default(),
            default_branch: "refs/heads/main".into(),
            refs: vec![RefEntry {
                name: "refs/heads/main".into(),
                commit,
                root_tree: t,
            }],
        }],
    };
    Crafted {
        _dir: dir,
        root,
        manifest,
        git_dir: g,
    }
}

#[test]
fn crafted_repo_collisions_and_skips() {
    let c = crafted();
    let out = c.root.join("co");
    let rep = build(&c.manifest, &opts(&out)).unwrap();
    let sc = Sidecar::load(&out).unwrap();
    let r = &sc.refs[0];
    let got: BTreeSet<String> = files_under(&out.join(&r.dir)).into_keys().collect();
    // Never outside DIR: only the layout's entries at the top.
    let top: BTreeSet<String> = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(
        top,
        ["checkouts.json", "objects", "r"].map(String::from).into()
    );
    // `.GIT/x` is never written: refused, served as not_indexed.
    assert_eq!(r.refused, vec![".GIT/x".to_string()]);
    assert_eq!(rep.refused, 1);
    if sc.case_sensitive_fs {
        assert!(r.collisions.is_empty());
        assert_eq!(
            got,
            [
                "Foo/a",
                "README",
                "back\\slash.txt",
                "foo/b",
                "late.txt",
                "latin.txt",
                "readme"
            ]
            .map(String::from)
            .into()
        );
    } else {
        // Bytewise order: Foo/a < README < foo/b < readme.
        assert_eq!(
            r.collisions,
            vec!["foo/b".to_string(), "readme".to_string()]
        );
        assert_eq!(rep.collisions, 2);
        assert_eq!(
            got,
            [
                "Foo/a",
                "README",
                "back\\slash.txt",
                "late.txt",
                "latin.txt"
            ]
            .map(String::from)
            .into()
        );
    }

    // Served: collisions are not_indexed; everything else equals native.
    let idx = c.root.join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2().index(&c.manifest, &idx).unwrap();
    let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&c.manifest, &idx, 1).unwrap());
    let native = native_core(&snap);
    let b = RgBackend::open(&out, snap.as_ref()).unwrap();
    let (core, counter) = alt_core(&snap, AltBackend::new(Arc::new(b)));
    let a = json!({"query": "COLLIDE_MARKER", "k": null});
    let n = call(&native, "search_code", &a);
    let g = call(&core, "search_code", &a);
    assert_eq!(n["ok"]["results"].as_array().unwrap().len(), 7, "{n}");
    // The shortfall entry, among the path-only counts (R114 stage B).
    let sk: Vec<&Value> = g["ok"]["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| !lanternfish_server::meta::is_path_only(s["reason"].as_str().unwrap()))
        .collect();
    assert_eq!(sk[0]["reason"], "not_indexed", "{g}");
    assert_eq!(g["ok"]["complete"], false);
    // An altered line keeps its own bytes.
    let own = (2, b"caf\xe9 ALTERED_MARKER".to_vec());
    let want = (vec![own.clone()], own);
    assert_eq!(alt::raw_lines(&native, "ALTERED_MARKER"), want);
    assert_eq!(alt::raw_lines(&core, "ALTERED_MARKER"), want);
    if sc.case_sensitive_fs {
        assert_eq!(sk[0]["count"], 1, "{g}");
    } else {
        assert_eq!(sk[0]["count"], 3, "{g}");
        assert_eq!(g["ok"]["complete"], false);
        let paths: Vec<&str> = g["ok"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["path"].as_str().unwrap())
            .collect();
        assert_eq!(
            paths,
            vec!["Foo/a", "README", "back\\slash.txt", "late.txt"]
        );
        // A filter that excludes the collided paths drops the entry.
        let a = json!({"query": "COLLIDE_MARKER", "k": null, "scope": {"path": "late.txt"}});
        assert_eq!(
            call(&native, "search_code", &a),
            call(&core, "search_code", &a)
        );
    }
    assert_eq!(counter.load(Ordering::Relaxed), 0);
}

#[test]
fn a_mirror_ref_moved_off_its_pin_fails_the_build() {
    let c = crafted();
    let t = &c.manifest.repos[0].refs[0].root_tree;
    let other = git(&c.git_dir, &["commit-tree", t, "-m", "moved"], None);
    git(&c.git_dir, &["update-ref", "refs/heads/main", &other], None);
    let out = c.root.join("co");
    let e = build(&c.manifest, &opts(&out)).unwrap_err();
    assert!(format!("{e:#}").contains("moved off"), "{e:#}");
    assert!(!out.join("checkouts.json").exists());
}

#[test]
fn the_builder_binary_runs() {
    let f = fixture();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let m = dir.path().join("m.json");
    std::fs::write(&m, serde_json::to_vec(&f.manifest).unwrap()).unwrap();
    let out = dir.path().join("co");
    let run = |extra: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_lanternfish-rg-checkouts"))
            .arg("--manifest")
            .arg(&m)
            .arg("--out")
            .arg(&out)
            .args(["--min-free-gb", "0"])
            .args(extra)
            .output()
            .unwrap()
    };
    let o = run(&["--dry-run"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(String::from_utf8_lossy(&o.stdout).contains("estimate"));
    assert!(!out.exists());
    let o = run(&["--refs", "default", "--repos", "fixtures/alpha*"]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let sc = Sidecar::load(&out).unwrap();
    assert_eq!(sc.refs.len(), 2);
    let o = run(&[]);
    assert!(!o.status.success(), "a non-empty --out must be refused");
    let o = run(&["--refs", "some"]);
    assert!(!o.status.success());
    // Default: the evaluation rules (1 MiB).
    assert_eq!(
        sc.skip_rules,
        lanternfish_core::SkipRules::LEGACY_D2.fingerprint()
    );
    // Review LOW (content-rules): beside a 2 MiB index, `--index-dir`
    // writes under that index's recorded rules, so `serve --backend rg`
    // accepts them.
    let two = lanternfish_core::SkipRules::with_max_content_bytes(2 << 20).unwrap();
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2()
        .with_rules(two.clone())
        .index(&f.manifest, &idx)
        .unwrap();
    let out2 = dir.path().join("co2");
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_lanternfish-rg-checkouts"))
        .arg("--manifest")
        .arg(&m)
        .arg("--out")
        .arg(&out2)
        .args(["--min-free-gb", "0", "--refs", "default"])
        .arg("--index-dir")
        .arg(&idx)
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert_eq!(Sidecar::load(&out2).unwrap().skip_rules, two.fingerprint());
}

/// Owner ruling (Stage 2): alt backends fail closed on an index built with
/// content globs. Writing checkouts under such rules, opening rg checkouts
/// beside such a snapshot, and connecting zoekt to it are all refused with
/// the reason, before anything is written or any request is made.
#[test]
fn content_globs_are_refused_by_every_alt_backend() {
    let f = fixture();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let globbed = lanternfish_core::SkipRules::LEGACY_D2
        .with_globs(vec![], vec!["vendor/**".into()])
        .unwrap();
    let idx = dir.path().join("idx");
    std::fs::create_dir_all(&idx).unwrap();
    SpikeEngine::legacy_d2()
        .with_rules(globbed.clone())
        .index(&f.manifest, &idx)
        .unwrap();
    let snap = SpikeSnapshot::open(&f.manifest, &idx, 1).unwrap();
    assert_eq!(snap.content_rules(), &globbed);
    let refused = |e: anyhow::Error| {
        let s = format!("{e:#}");
        assert!(s.contains("do not support content globs"), "{s}");
    };

    let out = dir.path().join("co");
    let mut o = opts(&out);
    o.rules = globbed.clone();
    refused(build(&f.manifest, &o).unwrap_err());
    assert!(!out.exists(), "nothing written");

    refused(RgBackend::open(checkouts(), &snap).unwrap_err());
    // Port 9 (discard) on loopback: the refusal comes before any request.
    refused(
        lanternfish_server::alt::zoekt::ZoektBackend::connect("http://127.0.0.1:9", &snap)
            .unwrap_err(),
    );

    // Without globs, the same snapshot shape is accepted.
    assert!(RgBackend::open(checkouts(), f.snap.as_ref()).is_ok());
}
