//! The RE2 emitter of the Zoekt backend (`alt::re2`) against a real
//! `zoekt-webserver` at the pin, on a scratch corpus built for the
//! byte-versus-UTF-8 and line-versus-file cases (design alt-backends §5.3).
//! Skipped with a message when the Zoekt binaries are absent;
//! `LANTERNFISH_REQUIRE_ZOEKT=1` turns the skip into a failure.
//!
//! For every pattern, Rust `regex::bytes` on the effective regex, line by
//! line (`lanternfish_core::split_lines`), is the reference:
//!
//! - positive: Zoekt's `(file, line)` set must equal it when the emitter
//!   says `exact`, and contain it when it says `superset`;
//! - negated: `MARK -content:<atom>` must give exactly the files without a
//!   matching line when the emitter says `exact`.
//!
//! The corpus holds the review's failing cases: `\s`/`[^z]` spanning a
//! newline under a NOT, nested classes and set operations, `\A`/`\z`, `\v`
//! in `\s`, Unicode case folding, and multi-byte and invalid UTF-8 lines.
//!
//! **RE2 gate** (thesis-test §5, §17.3): the same check against
//! `$LANTERNFISH_ZOEKT_RE2_BIN/zoekt-webserver` (a `re2_cgo` build) with
//! `ZOEKT_RE2_THRESHOLD_BYTES=0`. Every verdict must hold, apart from the
//! invalid-UTF-8 class (`invalid.txt`), whose differences are printed, not
//! failed. Skipped with a message without that build;
//! `LANTERNFISH_REQUIRE_ZOEKT_RE2=1` turns the skip into a failure.
//!
//! **Capped-profile probe** (thesis-test §17.3, black box at the pin):
//! over many shards, a big file and many small ones, under shard, total and
//! document caps, every returned file carries every matching line, and any
//! lost file comes with a signal the backend turns into `budget` (k
//! documents, `FileCount` past the documents, `FilesSkipped`,
//! `ShardsSkipped`, `MatchCount` at the total cap).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use lanternfish_core::{Query, QueryClass};
use lanternfish_harness::zoekt::{zoekt_available, zoekt_bin_dir};
use lanternfish_server::alt::re2;
use lanternfish_server::alt::zoekt::zoekt_quote;
use serde_json::{Value, json};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn skip() -> bool {
    let dir = zoekt_bin_dir();
    if zoekt_available() && dir.join("zoekt-index").is_file() {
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

/// The `re2_cgo` build's bin dir (`LANTERNFISH_ZOEKT_RE2_BIN`), or `None`
/// with a skip message; missing fails only under
/// `LANTERNFISH_REQUIRE_ZOEKT_RE2=1`.
fn re2_bin() -> Option<PathBuf> {
    let dir = std::env::var_os("LANTERNFISH_ZOEKT_RE2_BIN").map(PathBuf::from);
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

/// Files whose lines RE2 may lose (it stops at invalid UTF-8).
const INVALID_UTF8: &[&str] = &["invalid.txt"];

const CORPUS: &[(&str, &[u8])] = &[
    ("ok.txt", b"hello world\nworld x\n"),
    ("span.txt", b"world\n\nworld zz\n"),
    ("cat.txt", b"xyz cat here\nbat\n"),
    ("anchors.txt", b"x foo\nfoo bar\nlast foo\n"),
    ("vt.txt", b"vt\x0bsep\nvt sep\n"),
    ("kelvin.txt", "\u{212a}elvin\nkelvin\n".as_bytes()),
    (
        "utf8.txt",
        "a\u{e9}b\nfoo\u{e9}bar\nzz a\u{20ac}b\n\"q\u{e9}\"\n".as_bytes(),
    ),
    ("invalid.txt", b"a\xffb\nfoo\xe9bar\nx\xc3y\n"),
    ("words.txt", b"foo_bar foo\nx-- y\nxy\n"),
];

/// A corpus file as indexed: a `MARK` line, then its content.
fn file(name: &str) -> Vec<u8> {
    let (_, content) = CORPUS.iter().find(|(n, _)| *n == name).unwrap();
    let mut c = b"MARK\n".to_vec();
    c.extend_from_slice(content);
    c
}

fn query(p: &str, cs: bool) -> Query {
    Query {
        id: "t".into(),
        class: QueryClass::C1,
        pattern: p.into(),
        is_regex: true,
        case_sensitive: cs,
        filters: Default::default(),
        k: None,
    }
}

/// Rust per line: file -> matching line numbers (files with none omitted).
fn reference(q: &Query) -> BTreeMap<String, BTreeSet<u64>> {
    let re = regex::bytes::Regex::new(&q.effective_regex()).unwrap();
    let mut out = BTreeMap::new();
    for (name, _) in CORPUS {
        let content = file(name);
        let lines: BTreeSet<u64> = lanternfish_core::split_lines(&content)
            .filter(|(_, l)| re.is_match(l))
            .map(|(n, _)| n)
            .collect();
        if !lines.is_empty() {
            out.insert(name.to_string(), lines);
        }
    }
    out
}

fn search(agent: &ureq::Agent, url: &str, q: &str) -> BTreeMap<String, BTreeSet<u64>> {
    let v = search_raw(
        agent,
        url,
        q,
        json!({
            "ShardMaxMatchCount": 1u64 << 40,
            "TotalMaxMatchCount": 1u64 << 40,
            "NumContextLines": 0,
        }),
    );
    file_lines(&v)
}

/// `file -> matching line numbers` of a reply (`repo/file` keys when
/// `with_repo`).
fn file_lines(v: &Value) -> BTreeMap<String, BTreeSet<u64>> {
    file_lines_of(v, false)
}

fn file_lines_of(v: &Value, with_repo: bool) -> BTreeMap<String, BTreeSet<u64>> {
    let mut out = BTreeMap::new();
    for f in v["Result"]["Files"].as_array().cloned().unwrap_or_default() {
        let lines: BTreeSet<u64> = f["LineMatches"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter(|l| !l["FileName"].as_bool().unwrap_or(false))
            .filter_map(|l| l["LineNumber"].as_u64())
            .collect();
        let name = f["FileName"].as_str().unwrap().to_string();
        let key = if with_repo {
            format!("{}/{name}", f["Repository"].as_str().unwrap())
        } else {
            name
        };
        out.insert(key, lines);
    }
    out
}

/// One `/api/search` with `opts`; the whole reply.
fn search_raw(agent: &ureq::Agent, url: &str, q: &str, opts: Value) -> Value {
    let body = json!({"Q": q, "Opts": opts});
    let mut resp = agent
        .post(format!("{url}/api/search"))
        .header("content-type", "application/json")
        .send(serde_json::to_vec(&body).unwrap())
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.body_mut().read_to_string().unwrap();
    assert_eq!(status, 200, "{q}: {text}");
    let v: Value = serde_json::from_str(&text).unwrap();
    assert!(v["Error"].as_str().is_none_or(str::is_empty), "{q}: {v}");
    v
}

/// Index each of `dirs` (one shard per directory) with `bin`'s (or the
/// Go build's) `zoekt-index` and serve them with `bin`'s webserver and
/// `env`. Returns the server guard and its URL once `ready` holds.
fn serve(
    tmp: &Path,
    dirs: &[PathBuf],
    bin: &Path,
    env: &[(&str, &str)],
    ready: &dyn Fn(&str) -> bool,
) -> (Server, String) {
    let idx = tmp.join("idx");
    let home = tmp.join("home");
    std::fs::create_dir_all(&idx).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let indexer = if bin.join("zoekt-index").is_file() {
        bin.join("zoekt-index")
    } else {
        zoekt_bin_dir().join("zoekt-index")
    };
    let st = Command::new(indexer)
        .env_clear()
        .env("HOME", &home)
        .arg("-index")
        .arg(&idx)
        .args(dirs)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(st.success());
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let url = format!("http://127.0.0.1:{port}");
    let server = Server(
        Command::new(bin.join("zoekt-webserver"))
            .env_clear()
            .envs(env.iter().copied())
            .env("HOME", &home)
            .arg("-index")
            .arg(&idx)
            .arg("-listen")
            .arg(format!("127.0.0.1:{port}"))
            .args(["-rpc", "-html=false"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(60);
    while !(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() && ready(&url)) {
        assert!(Instant::now() < deadline, "zoekt-webserver did not come up");
        std::thread::sleep(Duration::from_millis(100));
    }
    (server, url)
}

fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .proxy(None)
        .build()
        .new_agent()
}

#[test]
fn emitter_against_zoekt() {
    if skip() {
        return;
    }
    emitter_check(&zoekt_bin_dir(), &[], false);
}

#[test]
fn re2_gate_emitter() {
    if skip() {
        return;
    }
    let Some(bin) = re2_bin() else {
        return;
    };
    emitter_check(&bin, &[("ZOEKT_RE2_THRESHOLD_BYTES", "0")], true);
}

/// The emitter check (module docs) against `bin`'s webserver; `re2`
/// prints instead of failing differences on [`INVALID_UTF8`] files.
fn emitter_check(bin: &Path, env: &[(&str, &str)], re2: bool) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let src = dir.path().join("corpus");
    std::fs::create_dir_all(&src).unwrap();
    for (name, _) in CORPUS {
        std::fs::write(src.join(name), file(name)).unwrap();
    }
    let agent = agent();
    let (_server, url) = serve(dir.path(), &[src], bin, env, &|url| {
        search(&agent, url, r#"case:yes content:"MARK""#).len() == CORPUS.len()
    });
    // Under the RE2 gate, the invalid-UTF-8 class is printed, not failed.
    let mut re2_diffs = 0usize;
    fn tolerate(
        re2: bool,
        what: &str,
        want: &mut BTreeMap<String, BTreeSet<u64>>,
        got: &mut BTreeMap<String, BTreeSet<u64>>,
    ) -> usize {
        let mut n = 0;
        if re2 {
            for f in INVALID_UTF8 {
                let (w, g) = (want.remove(*f), got.remove(*f));
                if w != g {
                    eprintln!("RE2 gate: {what}: {f}: want {w:?}, got {g:?}");
                    n += 1;
                }
            }
        }
        n
    }
    let all: BTreeSet<String> = CORPUS.iter().map(|(n, _)| n.to_string()).collect();

    // (pattern, case_sensitive, expected verdicts (exact, superset) for the
    // positive print, exact for the negated print).
    let cases: &[(&str, bool, (bool, bool), bool)] = &[
        (r"world\s+world", true, (true, true), true),
        ("world[^z]world", true, (false, true), false),
        (r"world\s*world", true, (true, true), true),
        ("[[ab]c]at", true, (true, true), true),
        ("[a-z&&[^aeiou]]at", true, (true, true), true),
        (r"\Afoo", true, (true, true), true),
        (r"o\z", true, (true, true), true),
        ("^foo", true, (true, true), true),
        ("foo$", true, (true, true), true),
        (r"vt\ssep", true, (true, true), true),
        ("kelvin", false, (false, true), true),
        ("a.b", true, (false, true), false),
        ("a..b", true, (false, false), false),
        ("a.*b", true, (true, true), true),
        (r#""[^"]*""#, true, (true, true), true),
        ("foo.bar", true, (false, true), false),
        (r"\bfoo\b", true, (true, true), true),
        (r"x\W*y", true, (true, true), true),
        ("x.y", true, (false, true), false),
        ("a.{0,3}b", true, (false, true), false),
        ("(?:hello|world) x", true, (true, true), true),
        ("[A-Z]{3}", true, (true, true), true),
    ];
    for &(p, cs, (pe, ps), ne) in cases {
        let q = query(p, cs);
        let full = reference(&q);
        let mut want = full.clone();
        let pos = re2::atom(&q, false).unwrap();
        assert_eq!((pos.exact, pos.superset), (pe, ps), "{p}: {pos:?}");
        let mut got = search(
            &agent,
            &url,
            &format!("case:yes content:{}", zoekt_quote(&pos.text)),
        );
        re2_diffs += tolerate(re2, p, &mut want, &mut got);
        if pos.exact {
            assert_eq!(got, want, "positive {p} ({})", pos.text);
        } else if pos.superset {
            for (f, ls) in &want {
                let g = got.get(f).cloned().unwrap_or_default();
                assert!(
                    ls.is_subset(&g),
                    "positive {p} lost {f} {ls:?} ({})",
                    pos.text
                );
            }
        }
        let neg = re2::atom(&q, true).unwrap();
        assert_eq!(neg.exact, ne, "{p} negated: {neg:?}");
        if neg.exact {
            let mut got: BTreeSet<String> = search(
                &agent,
                &url,
                &format!(
                    "case:yes (content:\"MARK\" -content:{})",
                    zoekt_quote(&neg.text)
                ),
            )
            .into_keys()
            .collect();
            let mut keep: BTreeSet<String> = all
                .iter()
                .filter(|f| !full.contains_key(*f))
                .cloned()
                .collect();
            if re2 {
                for f in INVALID_UTF8 {
                    if got.remove(*f) != keep.remove(*f) {
                        eprintln!("RE2 gate: negated {p}: {f} differs");
                        re2_diffs += 1;
                    }
                }
            }
            assert_eq!(got, keep, "negated {p} ({})", neg.text);
        }
    }
    // The review's failing case, verbatim: lanternfish keeps ok.txt.
    let q = query(r"world\s+world", true);
    let neg = re2::atom(&q, true).unwrap();
    let got = search(
        &agent,
        &url,
        &format!(
            "case:yes (content:\"hello\" -content:{})",
            zoekt_quote(&neg.text)
        ),
    );
    assert!(got.contains_key("ok.txt"), "{got:?}");
    if re2 {
        eprintln!("RE2 gate: {re2_diffs} difference(s) in the invalid-UTF-8 class");
    }
}

#[test]
fn capped_cuts_are_detectable() {
    if skip() {
        return;
    }
    probe_caps(&zoekt_bin_dir(), &[]);
}

#[test]
fn re2_gate_capped_cuts_are_detectable() {
    if skip() {
        return;
    }
    let Some(bin) = re2_bin() else {
        return;
    };
    probe_caps(&bin, &[("ZOEKT_RE2_THRESHOLD_BYTES", "0")]);
}

/// The capped-profile probe (module docs). Replies under caps can differ
/// run to run (the total cap skips shards non-deterministically), so each
/// configuration runs three times and only invariants are asserted.
fn probe_caps(bin: &Path, env: &[(&str, &str)]) {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let mut dirs = Vec::new();
    // 24 shards of 5 files with 3 matching lines each ...
    for r in 0..24 {
        let d = dir.path().join(format!("r{r:02}"));
        std::fs::create_dir_all(&d).unwrap();
        for i in 0..5 {
            std::fs::write(
                d.join(format!("f{i}.txt")),
                format!("needle {r} {i}\nneedle b\nneedle c\n"),
            )
            .unwrap();
        }
        dirs.push(d);
    }
    // ... and one with a 2000-line file among 40 small ones.
    let big = dir.path().join("big");
    std::fs::create_dir_all(&big).unwrap();
    let text: String = (0..2000).map(|i| format!("needle row {i}\n")).collect();
    std::fs::write(big.join("a_big.txt"), text).unwrap();
    for i in 0..40 {
        std::fs::write(big.join(format!("f{i:02}.txt")), format!("x\nneedle {i}\n")).unwrap();
    }
    dirs.push(big);
    let agent = agent();
    let q = r#"case:yes content:"needle""#;
    let total_files = 24 * 5 + 41;
    let unlimited = json!({
        "ShardMaxMatchCount": 1u64 << 40, "TotalMaxMatchCount": 1u64 << 40,
        "MaxDocDisplayCount": 0, "MaxMatchDisplayCount": 0, "NumContextLines": 0,
        "ChunkMatches": false,
    });
    let (_server, url) = serve(dir.path(), &dirs, bin, env, &|url| {
        file_lines_of(&search_raw(&agent, url, q, unlimited.clone()), true).len() == total_files
    });
    let truth = file_lines_of(&search_raw(&agent, &url, q, unlimited.clone()), true);
    assert_eq!(truth.len(), total_files);
    assert_eq!(truth["big/a_big.txt"].len(), 2000);
    let n = |v: &Value, k: &str| v["Result"][k].as_u64().unwrap_or(0);
    let (mut files_skipped, mut past_display) = (0, 0);
    for (shard, total, docs) in [
        (1u64, 10u64, 5usize),
        (2, 20, 5),
        (3, 30, 10),
        (10, 5000, 100),
        (5000, 10, 1000),
        (300, 3000, 10),
        (300, 3000, 1000),
    ] {
        for _ in 0..3 {
            let v = search_raw(
                &agent,
                &url,
                q,
                json!({
                    "ShardMaxMatchCount": shard, "TotalMaxMatchCount": total,
                    "MaxDocDisplayCount": docs, "MaxMatchDisplayCount": 0,
                    "NumContextLines": 0, "ChunkMatches": false,
                }),
            );
            let got = file_lines_of(&v, true);
            let label = format!("shard {shard} total {total} docs {docs}");
            // No cut inside a returned file.
            for (f, lines) in &got {
                assert_eq!(Some(lines), truth.get(f), "{label}: {f} lines cut");
            }
            // A lost file always comes with a signal the backend reads as
            // `budget` (alt::zoekt `capped_short`).
            let signal = got.len() >= docs
                || n(&v, "FileCount") != got.len() as u64
                || n(&v, "FilesSkipped") > 0
                || n(&v, "ShardsSkipped") > 0
                || n(&v, "FilesSkippedDueToCancellation") > 0
                || n(&v, "MatchCount") >= total;
            if got.len() < truth.len() {
                assert!(
                    signal,
                    "{label}: {} of {} files, no signal: {}",
                    got.len(),
                    truth.len(),
                    v["Result"]
                );
            }
            files_skipped += u64::from(n(&v, "FilesSkipped") > 0);
            past_display += u64::from(n(&v, "FileCount") > got.len() as u64);
        }
    }
    // The probe facts the rule rests on were exercised.
    assert!(files_skipped > 0, "the shard cap never moved FilesSkipped");
    assert!(
        past_display > 0,
        "FileCount never counted past MaxDocDisplayCount"
    );
}
