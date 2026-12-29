//! The Zoekt backend against a real `zoekt-webserver` on the fixtures
//! (design alt-backends §11.5, §11.6). Skipped with a message when the
//! pinned Zoekt binaries are absent; `LANTERNFISH_REQUIRE_ZOEKT=1` turns the
//! skip into a failure.
//!
//! - **Pin and probe facts**: the server's pin equals the harness's; the
//!   placeholder scan finds exactly the fixture files Zoekt skipped, and only
//!   `late_nul.txt` (searchable for lanternfish) becomes `not_indexed`.
//! - **Differential (I5)**: per pattern, an exhaustive all-refs probe
//!   classifies every row difference against the deviation list (§9): an
//!   extra row is a path lanternfish calls path-only or does not have, or a
//!   non-ASCII line (RE2 Unicode); a missing row lies on a ref with a
//!   `not_indexed` entry. The per-pattern counts are pinned. A pattern with
//!   no row difference must give the lanternfish answer on **every** request
//!   of the battery, up to the `not_indexed` disclosure (which only adds the
//!   entry, makes the answer incomplete and marks the ref inexact).
//! - **Navigation identity (I2)** and the catalog-only guard.
//! - **RE2 gate** (thesis-test §5, §17.3): the same differential against
//!   `$LANTERNFISH_ZOEKT_RE2_BIN/zoekt-webserver` (a `re2_cgo` build) with
//!   `ZOEKT_RE2_THRESHOLD_BYTES=0`, so RE2 matches every file. Every row
//!   difference must still be explained, the invalid-UTF-8 class (a lost
//!   row on a line lanternfish renders non-ASCII) aside, which is counted
//!   and printed. Skipped with a message without that variable or binary;
//!   `LANTERNFISH_REQUIRE_ZOEKT_RE2=1` (never `LANTERNFISH_REQUIRE_ZOEKT`)
//!   turns the skip into a failure.
//! - **Capped profile** (thesis-test §17.3): under `topk-shard:1` and
//!   `topk-shard:3`, every capped answer is either the uncapped Zoekt
//!   answer exactly or `complete:false` with `budget`, and never holds a
//!   row the uncapped exhaustive answer lacks. Replies may differ run to
//!   run (Zoekt's total cap is non-deterministic), so only these
//!   invariants are asserted.

#[path = "support/alt.rs"]
mod alt;
#[path = "support/cached.rs"]
mod cached;
#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/fixture_dir.rs"]
mod dirs;
#[path = "support/non_utf8.rs"]
mod non_utf8;
use dirs::fixture_dir;

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use alt::{alt_core, call, fixture, native_core, nav_battery, search_battery};
use lanternfish_core::Engine;
use lanternfish_harness::zoekt::{ZoektEngine, zoekt_available, zoekt_bin_dir};
use lanternfish_server::alt::AltBackend;
use lanternfish_server::alt::zoekt::{ZOEKT_PIN, ZoektBackend, ZoektLimits};
use lanternfish_server::core::Core;
use serde_json::{Value, json};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn skip() -> bool {
    if zoekt_available() {
        return false;
    }
    assert!(
        std::env::var("LANTERNFISH_REQUIRE_ZOEKT").as_deref() != Ok("1"),
        "LANTERNFISH_REQUIRE_ZOEKT=1 but the zoekt binaries are not installed"
    );
    // The RE2 gate needs the Go build too (indexer, fixture index): a
    // required gate never passes by skipping here.
    assert!(
        std::env::var("LANTERNFISH_REQUIRE_ZOEKT_RE2").as_deref() != Ok("1"),
        "LANTERNFISH_REQUIRE_ZOEKT_RE2=1 but the zoekt binaries are not installed"
    );
    eprintln!(
        "SKIPPED: zoekt binaries not installed (crates/lanternfish-harness/scripts/build_zoekt.sh)"
    );
    true
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The `re2_cgo` build's bin dir (`LANTERNFISH_ZOEKT_RE2_BIN`), or `None`
/// with a skip message; a missing build fails only under
/// `LANTERNFISH_REQUIRE_ZOEKT_RE2=1`.
fn re2_bin() -> Option<std::path::PathBuf> {
    let dir = std::env::var_os("LANTERNFISH_ZOEKT_RE2_BIN").map(std::path::PathBuf::from);
    if let Some(d) = dir.filter(|d| d.join("zoekt-webserver").is_file()) {
        return Some(d);
    }
    assert!(
        std::env::var("LANTERNFISH_REQUIRE_ZOEKT_RE2").as_deref() != Ok("1"),
        "LANTERNFISH_REQUIRE_ZOEKT_RE2=1 but $LANTERNFISH_ZOEKT_RE2_BIN/zoekt-webserver is missing"
    );
    eprintln!(
        "SKIPPED: RE2 gate needs LANTERNFISH_ZOEKT_RE2_BIN=<dir of a re2_cgo zoekt-webserver>"
    );
    None
}

/// Index the fixtures with the harness Zoekt engine and serve the shards
/// on a free loopback port. Returns the server guard and the backend.
fn start(dir: &Path) -> (Server, ZoektBackend, String) {
    start_with(dir, &zoekt_bin_dir(), &[])
}

/// [`start`] with the webserver from `bin` and extra environment.
fn start_with(dir: &Path, bin: &Path, env: &[(&str, &str)]) -> (Server, ZoektBackend, String) {
    let f = fixture();
    let idx = dir.join("zoekt");
    std::fs::create_dir_all(&idx).unwrap();
    {
        // The engine's own server dies with it.
        let mut e = ZoektEngine::new();
        e.index(&f.manifest, &idx).unwrap();
    }
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let port = free_port();
    let url = format!("http://127.0.0.1:{port}");
    let mut cmd = Command::new(bin.join("zoekt-webserver"));
    lanternfish_core::git::scrub_env(&mut cmd);
    let child = cmd
        .envs(env.iter().copied())
        .env("HOME", &home)
        .arg("-index")
        .arg(idx.join("shards"))
        .arg("-listen")
        .arg(format!("127.0.0.1:{port}"))
        .args(["-rpc", "-html=false"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let server = Server(child);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match ZoektBackend::connect(&url, f.snap.as_ref()) {
            Ok(b) if b.missing_refs().is_empty() => return (server, b, url),
            r => {
                assert!(
                    Instant::now() < deadline,
                    "zoekt-webserver did not come up: {:?}",
                    r.err()
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

type Row = (String, String, String);

/// Rows of a `matches` / `files` answer: `(repo, ref, path) -> lines`.
fn rows(v: &Value) -> BTreeMap<Row, Vec<(u64, String)>> {
    v["ok"]["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| {
            // `files` rows carry a count, `repo_counts` rows two.
            let lines = r["lines"]
                .as_array()
                .map(|ls| {
                    ls.iter()
                        .map(|l| (l[0].as_u64().unwrap(), l[1].as_str().unwrap().to_string()))
                        .collect()
                })
                .unwrap_or_else(|| {
                    vec![(
                        r["match_count"].as_u64().unwrap_or(0),
                        r["file_count"].to_string(),
                    )]
                });
            (
                (
                    r["repo"].as_str().unwrap().to_string(),
                    r["ref"].as_str().unwrap().to_string(),
                    r["path"].as_str().unwrap_or_default().to_string(),
                ),
                lines,
            )
        })
        .collect()
}

/// `(repo, ref)` of every `not_indexed` entry.
fn not_indexed_refs(v: &Value) -> BTreeSet<(String, String)> {
    v["ok"]["skipped"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter(|e| e["reason"] == "not_indexed")
                .map(|e| {
                    (
                        e["scope"]["repo"].as_str().unwrap().to_string(),
                        e["scope"]["ref"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The Zoekt answer with its `not_indexed` disclosure undone, given the
/// lanternfish answer `n` (see the module docs). Panics if the disclosure
/// is not well-formed.
fn undisclose(z: &Value, n: &Value) -> Value {
    let mut z = z.clone();
    let refs = not_indexed_refs(&z);
    if refs.is_empty() || z.get("ok").is_none() {
        return z;
    }
    let o = &mut z["ok"];
    assert_eq!(o["complete"], false, "{o}");
    assert_eq!(o["exact_topk"], false, "{o}");
    assert_eq!(o["truncation_reason"]["kind"], "budget", "{o}");
    let sk: Vec<Value> = o["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["reason"] != "not_indexed")
        .cloned()
        .collect();
    o["skipped"] = Value::Array(sk);
    for f in ["complete", "exact_topk", "truncation_reason"] {
        o[f] = n["ok"][f].clone();
    }
    if let Some(rows) = o["results"].as_array() {
        let rows: Vec<Value> = rows
            .iter()
            .filter_map(|r| {
                let key = (
                    r["repo"].as_str().unwrap_or_default().to_string(),
                    r["ref"].as_str().unwrap_or_default().to_string(),
                );
                if r.get("exact").is_none() || !refs.contains(&key) {
                    return Some(r.clone());
                }
                // repo_counts: an inexact ref has a row even without a match.
                assert_eq!(r["exact"], false, "{r}");
                if r["match_count"] == 0 {
                    return None;
                }
                let mut r = r.clone();
                r["exact"] = json!(true);
                Some(r)
            })
            .collect();
        o["results"] = Value::Array(rows);
    }
    z.as_object_mut().unwrap().remove("text");
    z
}

fn without_text(v: &Value) -> Value {
    let mut v = v.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("text");
    }
    v
}

/// `(repo, ref, path) -> (searchable, reason)` for every catalog file.
fn verdicts(native: &Core) -> BTreeMap<Row, Option<String>> {
    let g = call(
        native,
        "glob",
        &json!({"pattern": "**", "refs": ["refs/**"], "k": 10000}),
    );
    // Incomplete only by the non-UTF-8 path, which no tool can name.
    assert_eq!(g["ok"]["truncation_reason"], Value::Null, "{g}");
    g["ok"]["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                (
                    r["repo"].as_str().unwrap().to_string(),
                    r["ref"].as_str().unwrap().to_string(),
                    r["path"].as_str().unwrap().to_string(),
                ),
                r["reason"].as_str().map(String::from),
            )
        })
        .collect()
}

fn non_ascii(lines: &[(u64, String)]) -> bool {
    lines.iter().any(|(_, t)| !t.is_ascii())
}

/// Classify the row differences of one exhaustive `matches` probe.
/// Returns `(extra, missing)`; panics on an unexplained difference.
fn classify(
    q: &Value,
    n: &Value,
    z: &Value,
    verdicts: &BTreeMap<Row, Option<String>>,
    re2_lost: &mut usize,
) -> (usize, usize) {
    let (nr, zr) = (rows(n), rows(z));
    let ni = not_indexed_refs(z);
    let mut extra = 0;
    let mut missing = 0;
    for (k, zl) in &zr {
        assert!(!k.2.is_empty(), "{q}: the probe must list files");
        match nr.get(k) {
            None => {
                let explained = match verdicts.get(k) {
                    // Symlinks, LFS pointers: content in Zoekt (§9).
                    Some(Some(reason)) => reason == "symlink" || reason == "lfs_pointer",
                    // A path lanternfish does not hold: a non-UTF-8 path.
                    None => true,
                    // Searchable for both: only RE2 Unicode folding.
                    Some(None) => non_ascii(zl),
                };
                assert!(explained, "{q}: unexplained extra row {k:?} {zl:?}");
                extra += 1;
            }
            Some(nl) if nl != zl => {
                assert!(
                    non_ascii(nl) || non_ascii(zl),
                    "{q}: lines differ on {k:?}: lanternfish {nl:?}, zoekt {zl:?}"
                );
                extra += 1;
            }
            Some(_) => {}
        }
    }
    for (k, nl) in &nr {
        if !zr.contains_key(k) {
            if *re2_lost != usize::MAX && non_ascii(nl) {
                // RE2 gate: the invalid-UTF-8 class (RE2 stops at an
                // invalid byte), counted, not failed.
                eprintln!("{q}: RE2 lost {k:?} {nl:?}");
                *re2_lost += 1;
                continue;
            }
            assert!(
                ni.contains(&(k.0.clone(), k.1.clone())),
                "{q}: missing row {k:?} without a not_indexed entry for its ref"
            );
            missing += 1;
        }
    }
    (extra, missing)
}

#[test]
fn zoekt_backend_on_the_fixtures() {
    if skip() {
        return;
    }
    assert_eq!(ZOEKT_PIN, lanternfish_harness::zoekt::ZOEKT_PIN);
    differential(&zoekt_bin_dir(), &[], false);
}

#[test]
fn re2_gate_on_the_fixtures() {
    if skip() {
        return;
    }
    let Some(bin) = re2_bin() else {
        return;
    };
    differential(&bin, &[("ZOEKT_RE2_THRESHOLD_BYTES", "0")], true);
}

/// The fixture differential (see the module docs) against the webserver
/// in `bin`; `re2` allows and counts the invalid-UTF-8 class instead of
/// pinning the per-pattern table.
fn differential(bin: &Path, env: &[(&str, &str)], re2: bool) {
    let f = fixture();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (_server, z, _url) = start_with(dir.path(), bin, env);
    let mut re2_lost = if re2 { 0 } else { usize::MAX };

    // Placeholders: exactly the files Zoekt skipped at index time.
    let ph: BTreeMap<String, Vec<String>> = z
        .placeholders()
        .iter()
        .map(|((r, f), p)| (format!("{r}@{f}"), p.iter().cloned().collect()))
        .collect();
    assert_eq!(
        ph,
        BTreeMap::from([(
            "fixtures/edge@refs/heads/main".to_string(),
            vec![
                "binary.bin".to_string(),
                "late_nul.txt".to_string(),
                "too_large.txt".to_string()
            ]
        )])
    );

    let native = native_core(&f.snap);
    let (zc, counter) = alt_core(&f.snap, AltBackend::new(Arc::new(z)));
    let verdicts = verdicts(&native);

    // Per-pattern probe, then the battery.
    let battery = search_battery();
    let mut table: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut dirty: BTreeSet<String> = BTreeSet::new();
    let base_of = |a: &Value| {
        let mut b = json!({"query": a["query"]});
        for k in ["regex", "case_sensitive", "syntax"] {
            if let Some(x) = a.get(k) {
                b[k] = x.clone();
            }
        }
        if let Some(r) = a.get("scope").and_then(|s| s.get("repos")) {
            b["scope"] = json!({"repos": r});
        }
        b
    };
    let mut seen_bases = BTreeSet::new();
    for a in &battery {
        let base = base_of(a);
        if !seen_bases.insert(base.to_string()) {
            continue;
        }
        let mut probe = base.clone();
        // The probe lists lines: drop a `select:` (repo_counts / files).
        if let Some(q) = probe["query"].as_str() {
            probe["query"] = json!(q.replace("select:repo ", "").replace("select:file ", ""));
        }
        probe["k"] = Value::Null;
        probe["refs"] = json!(["refs/**"]);
        let n = call(&native, "search_code", &probe);
        let zz = call(&zc, "search_code", &probe);
        if n.get("err").is_some() || zz.get("err").is_some() {
            assert_eq!(without_text(&n), without_text(&zz), "{probe}");
            continue;
        }
        let lost_before = re2_lost;
        let (extra, missing) = classify(&probe, &n, &zz, &verdicts, &mut re2_lost);
        if extra + missing > 0 || re2_lost != lost_before {
            dirty.insert(base.to_string());
            table.insert(
                base["query"].as_str().unwrap().to_string(),
                (extra, missing),
            );
        }
    }
    let (mut compared, mut disclosed) = (0, 0);
    for a in &battery {
        if dirty.contains(&base_of(a).to_string()) {
            continue;
        }
        let n = call(&native, "search_code", a);
        let zz = call(&zc, "search_code", a);
        if not_indexed_refs(&zz).is_empty() {
            assert_eq!(n, zz, "request {a}");
        } else {
            assert_eq!(without_text(&n), undisclose(&zz, &n), "request {a}");
            disclosed += 1;
        }
        compared += 1;
    }
    assert!(compared > battery.len() / 2, "compared {compared}");
    assert!(
        disclosed > 10,
        "the late NUL disclosure was exercised ({disclosed})"
    );
    // Every row difference, per pattern: (extra rows, missing rows) in the
    // exhaustive all-refs probe, each explained by `classify`.
    // The deviations of harness/tests/zoekt_fixtures.rs, seen through the
    // server: symlink target (G04), lossy non-UTF-8 path (G05, and its
    // content for broad patterns), RE2 Unicode folding (G09 kelvin, G10
    // ſtop, G24 CAFÉ, and the broad patterns), LFS pointer (G26), and the
    // late NUL file (G06), which is missing **and disclosed**.
    let expected: BTreeMap<String, (usize, usize)> = [
        ("CAFÉ", (1, 0)),
        ("LATE_NUL_MARKER", (0, 1)),
        ("NON_UTF8_PATH_MARKER", (1, 0)),
        ("SYMLINK_TARGET_MARKER", (1, 0)),
        ("[A-Z]{3}[0-9]+", (1, 0)),
        ("[a-z]+", (4, 1)),
        ("e", (3, 1)),
        ("git-lfs", (1, 0)),
        ("kelvin", (1, 0)),
        ("stop", (1, 0)),
    ]
    .into_iter()
    .map(|(q, c)| (q.to_string(), c))
    .collect();
    if re2 {
        // Every difference was explained by `classify`; the table may
        // differ from the Go build's only by the RE2 class.
        eprintln!("RE2 gate: table {table:?}; rows lost to the invalid-UTF-8 class: {re2_lost}");
    } else {
        assert_eq!(table, expected);
    }
    assert_eq!(
        counter.load(Ordering::Relaxed),
        0,
        "alt core reached the engine"
    );

    // Navigation (I2).
    for (tool, a) in nav_battery(&f.manifest) {
        assert_eq!(call(&native, tool, &a), call(&zc, tool, &a), "{tool} {a}");
    }
    assert_eq!(counter.load(Ordering::Relaxed), 0);

    // explain_query reports neither index facts nor the engine; the Zoekt
    // query is in the operator-only plan.
    let e = call(
        &zc,
        "explain_query",
        &json!({"query": "healthHandler", "case_sensitive": false, "scope": {"repos": ["fixtures/alpha"]}}),
    );
    assert!(e["ok"]["results"].get("backend").is_none(), "{e}");
    let b = serde_json::to_value(alt::plan(
        &zc,
        &json!({"query": "healthHandler", "case_sensitive": false, "scope": {"repos": ["fixtures/alpha"]}}),
    ))
    .unwrap();
    let b = &b;
    assert_eq!(b["name"], "zoekt", "{e}");
    assert_eq!(
        b["query"],
        r#"case:yes (repo:"^fixtures/alpha$") content:"(?i)healthHandler""#
    );
    assert_eq!(b["pin"], ZOEKT_PIN);
}

/// R107: an incomplete answer whose only entries are `non_utf8_path`
/// (nothing cut).
fn only_non_utf8(v: &Value) -> bool {
    v["ok"]["truncation_reason"].is_null()
        && v["ok"]["skipped"]
            .as_array()
            .is_some_and(|s| !s.is_empty() && s.iter().all(|e| e["reason"] == "non_utf8_path"))
}

/// R107: whether a battery call matches edge's file at a non-UTF-8 path.
fn battery_hits_non_utf8(a: &Value) -> bool {
    non_utf8::hit(
        a["query"].as_str().unwrap(),
        a["regex"] == true,
        a["case_sensitive"] == true,
    ) && a["scope"]["repos"]
        .as_array()
        .is_none_or(|r| r.iter().any(|x| x == non_utf8::REPO))
}

#[test]
fn capped_profile_on_the_fixtures() {
    if skip() {
        return;
    }
    let f = fixture();
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (_server, z, url) = start(dir.path());
    let (plain, _) = alt_core(&f.snap, AltBackend::new(Arc::new(z)));
    let battery = search_battery();
    for limits in ["topk-shard:1", "topk-shard:3"] {
        let mut cz = ZoektBackend::connect(&url, f.snap.as_ref()).unwrap();
        cz.set_limits(limits.parse::<ZoektLimits>().unwrap());
        let (capped, counter) = alt_core(&f.snap, AltBackend::new(Arc::new(cz)));
        let (mut exact, mut cut) = (0, 0);
        for a in &battery {
            let c = call(&capped, "search_code", a);
            let u = call(&plain, "search_code", a);
            if u.get("err").is_some() || c.get("err").is_some() {
                assert_eq!(c, u, "{limits} {a}");
                continue;
            }
            // Nothing was cut (complete, or short only by a view entry such
            // as R122's `unknown_ref`, with no truncation): the uncapped
            // answer, byte for byte.
            if c["ok"]["complete"] == true || c["ok"]["truncation_reason"].is_null() {
                assert_eq!(c, u, "{limits} {a}");
                if a.get("k").is_some_and(|k| !k.is_null()) {
                    exact += 1;
                }
                continue;
            }
            // R107: a match in edge's file at a non-UTF-8 path, and nothing
            // cut: the uncapped answer, byte for byte, with exactly that
            // entry.
            if only_non_utf8(&c) {
                assert_eq!(c, u, "{limits} {a}");
                assert!(battery_hits_non_utf8(a), "{limits} {a}: {c}");
                assert_eq!(
                    non_utf8::entries(&c["ok"]["skipped"]),
                    non_utf8::want(true),
                    "{limits} {a}"
                );
                if a.get("k").is_some_and(|k| !k.is_null()) {
                    exact += 1;
                }
                continue;
            }
            // Never silently short: disclosed, and nothing invented.
            if u["ok"]["complete"] == true || only_non_utf8(&u) {
                assert_eq!(
                    c["ok"]["truncation_reason"]["kind"], "budget",
                    "{limits} {a}: {c}"
                );
                assert!(
                    c["ok"]["skipped"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|e| e["reason"] == "budget"),
                    "{limits} {a}: {c}"
                );
                cut += 1;
            }
            assert_eq!(c["ok"]["exact_topk"], false, "{limits} {a}: {c}");
            let mut all = a.clone();
            all["k"] = Value::Null;
            all.as_object_mut().unwrap().remove("per_repo_limit");
            let ua = call(&plain, "search_code", &all);
            let (cr, ur) = (rows(&c), rows(&ua));
            for (k, v) in &cr {
                assert_eq!(
                    ur.get(k),
                    Some(v),
                    "{limits} {a}: capped row {k:?} not in {ua}"
                );
            }
        }
        eprintln!("{limits}: {exact} exact top-k answers, {cut} disclosed cuts");
        assert!(cut > 0, "{limits}: no capped reply was cut");
        if limits == "topk-shard:3" {
            assert!(exact > 0, "{limits}: the exact branch never ran");
        }
        assert_eq!(counter.load(Ordering::Relaxed), 0);
    }
}

/// Index `m` with the harness Zoekt engine under `dir`, serve it and
/// connect a backend over the catalog `snap`.
fn start_on(
    dir: &Path,
    m: &lanternfish_core::Manifest,
    snap: &Arc<dyn lanternfish_server::snapshot::IndexSnapshot>,
) -> (Server, ZoektBackend) {
    let idx = dir.join("zoekt");
    std::fs::create_dir_all(&idx).unwrap();
    {
        let mut e = ZoektEngine::new();
        e.index(m, &idx).unwrap();
    }
    let home = dir.join("home");
    std::fs::create_dir_all(&home).unwrap();
    let port = free_port();
    let url = format!("http://127.0.0.1:{port}");
    let mut cmd = Command::new(zoekt_bin_dir().join("zoekt-webserver"));
    lanternfish_core::git::scrub_env(&mut cmd);
    let child = cmd
        .env("HOME", &home)
        .arg("-index")
        .arg(idx.join("shards"))
        .arg("-listen")
        .arg(format!("127.0.0.1:{port}"))
        .args(["-rpc", "-html=false"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let server = Server(child);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        match ZoektBackend::connect(&url, snap.as_ref()) {
            Ok(b) if b.missing_refs().is_empty() => return (server, b),
            r => {
                assert!(
                    Instant::now() < deadline,
                    "zoekt-webserver did not come up: {:?}",
                    r.err()
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

/// R123: the corpus of the Zoekt false-negative tests. `h/zi` holds a
/// `.sourcegraph/ignore` naming `vendor`; `h/zf` has none.
fn r123_corpus(
    dir: &Path,
) -> (
    lanternfish_core::Manifest,
    Arc<dyn lanternfish_server::snapshot::IndexSnapshot>,
) {
    let m = corpus::make_corpus(
        &dir.join("mirrors"),
        "r123",
        vec![
            (
                "h/zi",
                "main",
                vec![(
                    "main",
                    vec![
                        (".sourcegraph/ignore", "vendor\n".to_string()),
                        ("vendor/a.txt", "needle one\n".to_string()),
                        ("src/b.txt", "needle two\n".to_string()),
                    ],
                )],
            ),
            (
                "h/zf",
                "main",
                vec![(
                    "main",
                    vec![("src/c.txt", "alpha line\ngamma line\n".to_string())],
                )],
            ),
        ],
    );
    let snap = corpus::build_index(&m, &dir.join("idx"));
    (m, snap)
}

/// Each Zoekt answer equals the native one, or says it is short
/// (`complete: false` with a `skipped[]` entry); never fewer rows or
/// lines with `complete: true`.
fn never_silently_short(args: &[Value]) {
    let dir = tempfile::tempdir().unwrap();
    let (m, snap) = r123_corpus(dir.path());
    let (_server, b) = start_on(dir.path(), &m, &snap);
    let native = native_core(&snap);
    let (zoekt, _) = alt_core(&snap, AltBackend::new(Arc::new(b)));
    for args in args {
        let n = call(&native, "search_code", args);
        let z = call(&zoekt, "search_code", args);
        assert_eq!(n["ok"]["complete"], true, "{args}: {n}");
        if z["ok"]["complete"] == true {
            assert_eq!(rows(&z), rows(&n), "{args}: zoekt {z}\nnative {n}");
        } else {
            assert!(
                !z["ok"]["skipped"].as_array().unwrap().is_empty(),
                "{args}: {z}"
            );
        }
    }
}

/// R123 (alt audit F1): zoekt-git-index leaves out every path a branch's
/// `.sourcegraph/ignore` lists (here `vendor`), with no placeholder; the
/// ref is disclosed as `not_indexed`.
#[test]
fn zoekt_discloses_paths_a_sourcegraph_ignore_drops() {
    if skip() {
        return;
    }
    never_silently_short(&[
        json!({"query": "needle", "k": null}),
        json!({"query": "needle", "mode": "files", "k": null}),
        json!({"query": "needle", "k": null, "scope": {"repos": ["h/zi"]}}),
    ]);
}

/// R155 (alt audit F2): an `And` that fails inside an `Or` loses its
/// matched atom's lines in Zoekt unless the query asks for them
/// (`(alpha beta) or gamma` on a file with alpha and gamma, no beta: Zoekt
/// alone gives the gamma line, the native engine both).
#[test]
fn zoekt_keeps_lines_of_atoms_under_a_false_and() {
    if skip() {
        return;
    }
    // The And false (beta absent), then true: a true And's atoms are
    // reached twice, and each line still counts once.
    never_silently_short(&[
        json!({"query": "(alpha beta) or gamma", "syntax": "zoekt",
               "k": null, "scope": {"repos": ["h/zf"]}}),
        json!({"query": "(alpha gamma) or beta", "syntax": "zoekt",
               "k": null, "scope": {"repos": ["h/zf"]}}),
        json!({"query": "(alpha gamma) or beta", "syntax": "zoekt", "mode": "files",
               "k": null, "scope": {"repos": ["h/zf"]}}),
    ]);
}

// ---- R155 generative check -------------------------------------------
//
// Random formulas over eight atoms against the real Zoekt, the native
// core, and an oracle that shares no code with the product: each atom is
// a per-line regex, a file matches when the formula holds over the atoms
// it contains, and the lines are every line any positive atom matches.

/// `(query text, oracle regex)`. Lower-case terms fold case.
const GEN_ATOMS: &[(&str, &str)] = &[
    ("alpha", r"(?i)alpha"),
    (r"\bbravo\b", r"(?i)\bbravo\b"),
    ("char.ie", r"(?i)char.ie"),
    ("Delta", r"Delta"),
    ("\"echo|golf\"", r"(?i)echo|golf"),
    ("kilo+", r"(?i)kilo+"),
    ("zulu", r"(?i)zulu"),   // in no file
    ("hotel", r"(?i)hotel"), // in one file
];

#[derive(Clone)]
enum Q {
    A(usize),
    And(Vec<Q>),
    Or(Vec<Q>),
    Not(Box<Q>),
}

fn q_text(n: &Q) -> String {
    let join = |xs: &[Q], sep: &str| {
        let parts: Vec<String> = xs.iter().map(q_text).collect();
        format!("({})", parts.join(sep))
    };
    match n {
        Q::A(i) => GEN_ATOMS[*i].0.to_string(),
        Q::And(xs) => join(xs, " "),
        Q::Or(xs) => join(xs, " or "),
        Q::Not(x) if matches!(**x, Q::Not(_)) => format!("-({})", q_text(x)),
        Q::Not(x) => format!("-{}", q_text(x)),
    }
}

/// Does the formula hold when atom `i` is true exactly where `t[i]`?
fn q_holds(n: &Q, t: &[bool]) -> bool {
    match n {
        Q::A(i) => t[*i],
        Q::And(xs) => xs.iter().all(|x| q_holds(x, t)),
        Q::Or(xs) => xs.iter().any(|x| q_holds(x, t)),
        Q::Not(x) => !q_holds(x, t),
    }
}

/// The atoms outside every `Not`.
fn q_positive(n: &Q, out: &mut BTreeSet<usize>) {
    match n {
        Q::A(i) => {
            out.insert(*i);
        }
        Q::Not(_) => {}
        Q::And(xs) | Q::Or(xs) => xs.iter().for_each(|x| q_positive(x, out)),
    }
}

/// Positive atoms reached through true nodes only: what Zoekt reports
/// without the translation's fix.
fn q_reached(n: &Q, t: &[bool], out: &mut BTreeSet<usize>) {
    if !q_holds(n, t) {
        return;
    }
    match n {
        Q::A(i) => {
            out.insert(*i);
        }
        Q::Not(_) => {}
        Q::And(xs) | Q::Or(xs) => xs.iter().for_each(|x| q_reached(x, t, out)),
    }
}

/// xorshift64: a fixed seed gives the same queries on every run.
struct Xorshift(u64);

impl Xorshift {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn gen_q(r: &mut Xorshift, depth: u32) -> Q {
    if depth >= 3 || r.below(100) < 30 {
        // The six present atoms often, `zulu` and `hotel` rarely.
        let x = r.below(20);
        return Q::A(if x < 18 {
            (x % 6) as usize
        } else {
            (x - 12) as usize
        });
    }
    let k = 2 + r.below(2) as usize;
    let kids = |r: &mut Xorshift| (0..k).map(|_| gen_q(r, depth + 1)).collect::<Vec<_>>();
    match r.below(100) {
        0..=37 => Q::And(kids(r)),
        38..=79 => Q::Or(kids(r)),
        _ => Q::Not(Box::new(gen_q(r, depth + 1))),
    }
}

/// One file per subset of the six present atoms, with case and
/// alternation variants and a few lines shared between atoms.
fn gen_files() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for mask in 0u32..64 {
        let has = |b: u32| mask & (1 << b) != 0;
        let mut lines = vec!["filler line".to_string()];
        if has(0) {
            lines.push(
                if mask % 3 == 0 {
                    "x ALPHA x"
                } else {
                    "x alpha x"
                }
                .into(),
            );
        }
        if has(1) {
            lines.push("bravo here".into());
        } else if mask % 5 == 2 {
            lines.push("bravoless".into()); // no word match
        }
        if has(2) {
            lines.push("charlie".into());
        }
        if has(3) {
            lines.push("Delta".into());
        } else if mask % 4 == 1 {
            lines.push("delta lower".into()); // not `Delta`
        }
        if has(4) {
            lines.push(if mask % 2 == 0 { "echo" } else { "golf" }.into());
        }
        if has(5) {
            lines.push("kiloooo".into());
        }
        if has(0) && has(3) && mask % 5 == 0 {
            lines.push("alpha Delta together".into());
        }
        if has(1) && has(2) && mask % 7 == 0 {
            lines.push("bravo charlie".into());
        }
        if mask == 7 {
            lines.push("hotel".into());
        }
        lines.push("tail".into());
        out.push((format!("f/m{mask:02}.txt"), lines.join("\n") + "\n"));
    }
    out
}

/// R155: random formulas, fixed seed. Native equals the oracle; a Zoekt
/// answer that says `complete` equals the native one (never fewer lines);
/// an incomplete one carries a `skipped[]` entry. The oracle must find
/// lines only under a false ancestor in some query, or the run proves
/// nothing.
#[test]
fn zoekt_generative_formulas_never_silently_short() {
    if skip() {
        return;
    }
    const RANDOM_QUERIES: usize = 600;
    let dir = tempfile::tempdir().unwrap();
    let files = gen_files();
    let specs: Vec<(&'static str, String)> = files
        .iter()
        .map(|(p, c)| (&*Box::leak(p.clone().into_boxed_str()), c.clone()))
        .collect();
    let m = corpus::make_corpus(
        &dir.path().join("mirrors"),
        "r155gen",
        vec![("g/gen", "main", vec![("main", specs)])],
    );
    let snap = corpus::build_index(&m, &dir.path().join("idx"));
    let (_server, b) = start_on(dir.path(), &m, &snap);
    let native = native_core(&snap);
    let (zoekt, _) = alt_core(&snap, AltBackend::new(Arc::new(b)));

    let res: Vec<regex::Regex> = GEN_ATOMS
        .iter()
        .map(|a| regex::Regex::new(a.1).unwrap())
        .collect();
    // Per file: its lines and which atoms match some line.
    let per_file: Vec<(String, Vec<String>, Vec<bool>)> = files
        .iter()
        .map(|(p, c)| {
            let ls: Vec<String> = c.lines().map(str::to_string).collect();
            let t = res
                .iter()
                .map(|r| ls.iter().any(|l| r.is_match(l)))
                .collect();
            (p.clone(), ls, t)
        })
        .collect();

    use Q::{A, And, Not, Or};
    let mut qs: Vec<Q> = vec![
        Or(vec![And(vec![And(vec![A(0), A(1)]), A(2)]), A(3)]),
        Or(vec![And(vec![Or(vec![A(0), A(1)]), A(2)]), A(3)]),
        Or(vec![
            And(vec![A(0), Not(Box::new(And(vec![A(1), A(2)])))]),
            A(3),
        ]),
        And(vec![Or(vec![And(vec![A(0), A(1)]), A(2)]), A(3)]),
        Or(vec![And(vec![A(0), A(6)]), A(3)]),
        Or(vec![And(vec![A(0), A(7)]), A(2)]),
        Or(vec![
            And(vec![Not(Box::new(A(0))), Not(Box::new(A(3)))]),
            A(2),
        ]),
        Or(vec![
            Or(vec![And(vec![A(0), A(3)]), And(vec![A(2), A(4)])]),
            A(5),
        ]),
        Or(vec![And(vec![A(1), A(2)]), A(1)]),
        Or(vec![Not(Box::new(Not(Box::new(A(0))))), A(3)]),
    ];
    let mut rng = Xorshift(0x9E37_79B9_7F4A_7C15);
    qs.extend((0..RANDOM_QUERIES).map(|_| gen_q(&mut rng, 0)));

    let started = Instant::now();
    let mut teeth = 0; // queries with a line found only under a false ancestor
    let mut bad: Vec<String> = Vec::new();
    for f in &qs {
        let q = q_text(f);
        let args = json!({"query": q, "syntax": "zoekt", "k": null,
                          "scope": {"repos": ["g/gen"]}});
        let n = call(&native, "search_code", &args);
        let z = call(&zoekt, "search_code", &args);
        if n.get("err").is_some() {
            // Not a valid query: Zoekt gives the same error.
            if z != n {
                bad.push(format!("error differs for {q}: native {n} zoekt {z}"));
            }
            continue;
        }
        // Oracle: lines of every positive atom, in files the formula holds for.
        let mut pos = BTreeSet::new();
        q_positive(f, &mut pos);
        let mut want: BTreeMap<String, Vec<u64>> = BTreeMap::new();
        let mut lost = false;
        for (p, ls, t) in &per_file {
            if !q_holds(f, t) {
                continue;
            }
            let mut reached = BTreeSet::new();
            q_reached(f, t, &mut reached);
            let mut v = Vec::new();
            for (i, l) in ls.iter().enumerate() {
                if pos.iter().any(|&a| res[a].is_match(l)) {
                    v.push(i as u64 + 1);
                    lost |= !reached
                        .iter()
                        .any(|&a| pos.contains(&a) && res[a].is_match(l));
                }
            }
            want.insert(p.clone(), v);
        }
        teeth += usize::from(lost);
        let got: BTreeMap<String, Vec<u64>> = rows(&n)
            .into_iter()
            .map(|(k, v)| (k.2, v.into_iter().map(|x| x.0).collect()))
            .collect();
        if got != want {
            bad.push(format!(
                "native != oracle for {q}: native {got:?} oracle {want:?}"
            ));
        }
        if z["ok"]["complete"] == true {
            let (rz, rn) = (rows(&z), rows(&n));
            if rz != rn {
                bad.push(format!(
                    "zoekt != native for {q}:\n zoekt {rz:?}\n native {rn:?}"
                ));
            }
        } else if z["ok"]["skipped"].as_array().is_none_or(|a| a.is_empty()) {
            bad.push(format!("incomplete without skipped for {q}: {z}"));
        }
    }
    eprintln!(
        "generative formulas: {} queries, {teeth} with lines only under a false ancestor, \
         {} problems, {:?}",
        qs.len(),
        bad.len(),
        started.elapsed()
    );
    for b in bad.iter().take(10) {
        eprintln!("PROBLEM {b}");
    }
    assert!(teeth > 0, "no query exercised the defect");
    assert!(bad.is_empty(), "{} problems", bad.len());
}
