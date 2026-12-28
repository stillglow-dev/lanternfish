//! `POST /api/search` (design §17.6, as built §21) and the opt-in query log.
//!
//! - **Parity.** Every golden query, rendered by the harness's own
//!   `zoekt_query`, answers through `/api/search` with exactly the
//!   `(repo, ref, path, line, text)` set of an exhaustive `search_code`
//!   over `refs/**`. A `MaxDocDisplayCount` stop is a 200 with
//!   `FileCount` = files + 1; a budget cut is a 422, never a short list.
//! - **Binary.** The served endpoint (HTTP/1.0 request bytes like the
//!   harness client's, plus `Authorization`) answers the in-process body
//!   byte for byte; no token is a 401; `--budget-profile parity` is refused
//!   off loopback.
//! - **Query log.** Created 0600; key and log mode checks; one line per
//!   call on all three surfaces; no token bytes, no result text or paths,
//!   no generation; `snapshot` replaced by `true`; the principal hash is
//!   the keyed BLAKE3 and differs under another key; `log_full` once.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/fixture_dir.rs"]
mod fixture_dirs;

#[path = "support/non_utf8.rs"]
mod non_utf8;

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use lanternfish_core::fixtures;
use lanternfish_core::{BlobKey, Engine, Manifest, Query, QueryClass};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::meta;
use lanternfish_server::principal::{Principal, token_hash_hex};
use lanternfish_server::query_log::{Entry, LogOutcome, QueryLog};
use lanternfish_server::snapshot::{
    DocId, IndexSnapshot, Occ, OccExpander, Plan, RefInfo, RepoInfo, SpikeSnapshot, StaticSource,
};
use lanternfish_server::tools;
use lanternfish_server::trees::{MirrorTrees, TreeListing, TreeSource};
use lanternfish_server::visibility::{
    AllVisible, NotIndexed, PendingRef, PendingView, PermStale, Unavailable, Visibility,
    VisibleView,
};
use lanternfish_server::zoekt_api::{self, ApiReply, ApiSearchPolicy, PartialMode};
use roaring::RoaringBitmap;
use serde_json::{Value, json};

const ALICE: &str = "tok-alice-0123456789";
const BOB: &str = "tok-bob-0123456789";

struct Fixture {
    dir: tempfile::TempDir,
    manifest: Manifest,
    idx: std::path::PathBuf,
    snap: Arc<dyn IndexSnapshot>,
}

fn fixture() -> &'static Fixture {
    static F: OnceLock<Fixture> = OnceLock::new();
    F.get_or_init(|| {
        let dir = fixture_dirs::static_tempdir();
        let m = fixtures::build(&dir.path().join("fixtures")).unwrap();
        let idx = dir.path().join("idx");
        std::fs::create_dir_all(&idx).unwrap();
        SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
        let snap: Arc<dyn IndexSnapshot> = Arc::new(SpikeSnapshot::open(&m, &idx, 1).unwrap());
        let mp = dir.path().join("manifest.json");
        m.save(&mp).unwrap();
        Fixture {
            dir,
            manifest: m,
            idx,
            snap,
        }
    })
}

fn core(budgets: Budgets) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig {
            budgets,
            ..Default::default()
        },
    )
}

/// R107: whether `q` matches the fixtures' file at a non-UTF-8 path
/// (its pattern matches the line and its repo filter admits edge).
fn query_hits_non_utf8(q: &Query) -> bool {
    non_utf8::hit(&q.pattern, q.is_regex, q.case_sensitive)
        && q.filters
            .repo
            .as_ref()
            .is_none_or(|r| r.iter().any(|x| x == non_utf8::REPO))
}

/// Rescoped (R107): `s` without `fixtures/edge` when `q` matches edge's
/// file at a non-UTF-8 path, which makes the answer the 422 (tested in
/// `golden_queries_equal_exhaustive_search_code`).
fn off_edge(q: &Query, s: String) -> String {
    if query_hits_non_utf8(q) {
        format!("{s} {}", non_utf8::NOT_EDGE)
    } else {
        s
    }
}

/// [`MirrorTrees`] with no file at a non-UTF-8 path: the error-mode
/// goldens were captured before R107 and stay byte for byte (their broad
/// `e` matches edge's `bad-\xff.txt`; that 422 is
/// `a_matching_non_utf8_path_is_a_422_never_an_empty_200`).
#[derive(Debug, Default)]
struct NoNonUtf8(MirrorTrees);

impl TreeSource for NoNonUtf8 {
    fn list(
        &self,
        repo: &RepoInfo,
        tree: &str,
        rules: &lanternfish_core::SkipRules,
        indexed: &dyn Fn(&str) -> bool,
    ) -> anyhow::Result<Arc<TreeListing>> {
        let mut l = (*self.0.list(repo, tree, rules, indexed)?).clone();
        l.non_utf8_blobs.clear();
        Ok(Arc::new(l))
    }
    fn read_blob(&self, repo: &RepoInfo, oid: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.0.read_blob(repo, oid)
    }
    fn contains(
        &self,
        repo: &RepoInfo,
        commit: &str,
        tips: &[&str],
        cancel: &lanternfish_server::admission::CancelToken,
    ) -> anyhow::Result<Vec<Option<bool>>> {
        self.0.contains(repo, commit, tips, cancel)
    }
}

fn q(pattern: &str, regex: bool, cs: bool) -> Query {
    Query {
        id: pattern.into(),
        class: QueryClass::C1,
        pattern: pattern.into(),
        is_regex: regex,
        case_sensitive: cs,
        filters: Default::default(),
        k: None,
    }
}

fn battery() -> Vec<Query> {
    let mut v: Vec<Query> = fixtures::golden()
        .unwrap()
        .into_iter()
        .map(|c| c.query)
        .collect();
    for (p, re, cs) in [
        ("retries", false, false),
        ("feature", false, false),
        ("func", false, true),
        ("e", false, false),
        ("[a-z]+", true, false),
        ("Handler", false, true),
    ] {
        v.push(q(p, re, cs));
    }
    v
}

fn b64_decode(s: &str) -> Vec<u8> {
    let val = |c: u8| match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'+' => 62,
        b'/' => 63,
        _ => panic!("bad base64 {s:?}"),
    };
    let mut out = Vec::new();
    for ch in s.as_bytes().chunks(4) {
        let n = ch.iter().take_while(|&&c| c != b'=').count();
        let mut acc = 0u32;
        for (i, &c) in ch[..n].iter().enumerate() {
            acc |= u32::from(val(c)) << (18 - 6 * i);
        }
        out.extend_from_slice(&acc.to_be_bytes()[1..n]);
    }
    out
}

type Row = (String, String, String, u64, String);

/// `rows` with each text cut like `search_code` cuts shown lines (the
/// default 512-byte line budget, at a character boundary); `/api/search`
/// sends whole lines.
fn cut(rows: &BTreeSet<Row>) -> BTreeSet<Row> {
    let max = Budgets::default().line_bytes;
    rows.iter()
        .map(|r| {
            let mut t = r.4.clone();
            if t.len() > max {
                let mut end = max;
                while !t.is_char_boundary(end) {
                    end -= 1;
                }
                t.truncate(end);
            }
            (r.0.clone(), r.1.clone(), r.2.clone(), r.3, t)
        })
        .collect()
}

/// The rows of a 200 reply, lines decoded (and their `\n` checked).
fn api_rows(v: &Value) -> BTreeSet<Row> {
    let mut out = BTreeSet::new();
    for f in v["Result"]["Files"].as_array().unwrap() {
        let br = f["Branches"].as_array().unwrap();
        assert_eq!(br.len(), 1, "one entry per (repo, ref, path)");
        for l in f["LineMatches"].as_array().unwrap() {
            assert_eq!(l["FileName"], json!(false));
            let mut b = b64_decode(l["Line"].as_str().unwrap());
            assert_eq!(b.pop(), Some(b'\n'));
            out.insert((
                f["Repository"].as_str().unwrap().to_string(),
                br[0].as_str().unwrap().to_string(),
                f["FileName"].as_str().unwrap().to_string(),
                l["LineNumber"].as_u64().unwrap(),
                String::from_utf8(b).unwrap(),
            ));
        }
    }
    out
}

/// The rows of the search, and its answer. With `k: null`, the rows of
/// every page and the last page: one page holds what fits the agent's
/// client (`page::PAGE_BYTES`).
fn search_rows(core: &Core, who: &str, query: &str, k: Value) -> (BTreeSet<Row>, Value) {
    let every_page = k.is_null();
    let mut args = json!({"query": query, "syntax": "zoekt", "refs": ["refs/**"], "k": k});
    let mut out = BTreeSet::new();
    loop {
        let o = tools::call(
            core,
            &Principal::user(who),
            "search_code",
            &args,
            CancelToken::new(),
        )
        .unwrap();
        let v = o.structured;
        for r in v["results"].as_array().unwrap() {
            for l in r["lines"].as_array().unwrap() {
                out.insert((
                    r["repo"].as_str().unwrap().to_string(),
                    r["ref"].as_str().unwrap().to_string(),
                    r["path"].as_str().unwrap().to_string(),
                    l[0].as_u64().unwrap(),
                    l[1].as_str().unwrap().to_string(),
                ));
            }
        }
        match v["cursor"].as_str().filter(|_| every_page) {
            Some(c) => args["cursor"] = json!(c),
            None => return (out, v),
        }
    }
}

fn api(core: &Core, who: &str, body: &Value) -> (ApiReply, Value) {
    let r = zoekt_api::api_search(
        core,
        &Principal::user(who),
        body.to_string().as_bytes(),
        CancelToken::new(),
    );
    let v = serde_json::from_slice(&r.body).unwrap();
    (r, v)
}

// --------------------------------------------------------------- in process

#[test]
fn golden_queries_equal_exhaustive_search_code() {
    let core = core(Budgets::default());
    let mut nonempty = 0;
    let mut disclosed = 0;
    for query in battery() {
        let Some(s) = lanternfish_harness::zoekt::zoekt_query(&query) else {
            continue;
        };
        let (r, v) = api(&core, "alice", &json!({"Q": s, "Opts": {}}));
        if query_hits_non_utf8(&query) {
            // R107: a match in edge's file at a non-UTF-8 path, which has
            // no row: the 422 naming exactly that file's ref, and in
            // disclose mode a 200 with every row and `complete: false`.
            assert_eq!(r.status, 422, "{s}: {v}");
            assert_eq!(
                v["Error"].as_str(),
                Some(
                    "incomplete: non_utf8_path; this endpoint never returns a short list (see Lanternfish.skipped)"
                ),
                "{s}"
            );
            assert_eq!(
                v["Lanternfish"]["skipped"].as_array().unwrap().len(),
                1,
                "{s}: {v}"
            );
            assert_eq!(
                non_utf8::entries(&v["Lanternfish"]["skipped"]),
                non_utf8::want(true),
                "{s}"
            );
            let (want, env) = search_rows(&core, "alice", &s, Value::Null);
            assert_eq!(env["complete"], json!(false), "{s}");
            assert_eq!(
                non_utf8::entries(&env["skipped"]),
                non_utf8::want(true),
                "{s}"
            );
            let (r, v) = api(
                &core,
                "alice",
                &json!({"Q": s, "Opts": {"Lanternfish": {"Partial": "disclose"}}}),
            );
            assert_eq!(r.status, 200, "{s}: {v}");
            assert_eq!(v["Lanternfish"]["complete"], json!(false), "{s}");
            assert_eq!(
                non_utf8::entries(&v["Lanternfish"]["skipped"]),
                non_utf8::want(true),
                "{s}"
            );
            assert_eq!(cut(&api_rows(&v)), want, "{s}");
            disclosed += 1;
            continue;
        }
        assert_eq!(r.status, 200, "{s}: {v}");
        let res = &v["Result"];
        assert_eq!(res["FilesSkipped"], 0);
        assert_eq!(res["ShardsSkipped"], 0);
        assert_eq!(res["FilesSkippedDueToCancellation"], 0);
        let got = api_rows(&v);
        let (want, env) = search_rows(&core, "alice", &s, Value::Null);
        assert_eq!(env["complete"], json!(true), "{s}");
        assert_eq!(cut(&got), want, "{s}");
        let files = res["Files"].as_array().unwrap().len() as u64;
        assert_eq!(res["FileCount"], json!(files), "{s}");
        assert_eq!(res["MatchCount"], json!(got.len()), "{s}");
        nonempty += usize::from(!got.is_empty());
    }
    assert!(nonempty > 10);
    // G05, G18, `e` and `[a-z]+`.
    assert_eq!(disclosed, 4);
}

#[test]
fn a_requested_k_stop_is_a_200_with_one_more() {
    let core = core(Budgets::default());
    // Rescoped (R107): edge's file at a non-UTF-8 path matches "e".
    let s = "case:no content:\"e\" -repo:^fixtures/edge$";
    let (all, _) = search_rows(&core, "alice", s, Value::Null);
    let groups: BTreeSet<_> = all.iter().map(|r| (&r.0, &r.1, &r.2)).collect();
    assert!(groups.len() > 3);
    for k in [1u64, 3] {
        let (r, v) = api(
            &core,
            "alice",
            &json!({"Q": s, "Opts": {"MaxDocDisplayCount": k, "Ignored": [1, 2]}}),
        );
        assert_eq!(r.status, 200, "{v}");
        let files = v["Result"]["Files"].as_array().unwrap().len() as u64;
        assert_eq!(files, k);
        assert_eq!(v["Result"]["FileCount"], json!(k + 1));
        let (want, env) = search_rows(&core, "alice", s, json!(k));
        assert_eq!(env["truncation_reason"]["kind"], "k_limit");
        assert_eq!(cut(&api_rows(&v)), want);
        assert_eq!(r.outcome.truncation.as_deref(), Some("k_limit"));
    }
    // k at least the group count: complete, no "one more".
    let (r, v) = api(
        &core,
        "alice",
        &json!({"Q": s, "Opts": {"MaxDocDisplayCount": groups.len()}}),
    );
    assert_eq!(r.status, 200);
    assert_eq!(v["Result"]["FileCount"], json!(groups.len()));
    assert_eq!(cut(&api_rows(&v)), all);
}

#[test]
fn a_budget_cut_or_deadline_is_a_422_never_a_short_list() {
    let tight = Budgets {
        verify_bytes_batch: 64,
        ..Budgets::default()
    };
    let core = core(tight);
    let (r, v) = api(&core, "alice", &json!({"Q": "e", "Opts": {}}));
    assert_eq!(r.status, 422, "{v}");
    assert!(v.get("Result").is_none());
    assert!(
        v["Error"]
            .as_str()
            .unwrap()
            .starts_with("incomplete: budget")
    );
    assert_eq!(v["Lanternfish"]["complete"], json!(false));
    assert!(
        v["Lanternfish"]["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["reason"] == "budget")
    );
    // A k request cut by the budget is still a 422.
    let (r, _) = api(
        &core,
        "alice",
        &json!({"Q": "e", "Opts": {"MaxDocDisplayCount": 1000}}),
    );
    assert_eq!(r.status, 422);
    // The parity profile does not cut.
    // Rescoped (R107): edge's file at a non-UTF-8 path matches "e".
    let (r, _) = api(
        &self::core(Budgets::parity()),
        "alice",
        &json!({"Q": format!("e {}", non_utf8::NOT_EDGE)}),
    );
    assert_eq!(r.status, 200);
    // An expired deadline.
    let core = self::core(Budgets::default());
    let r = zoekt_api::api_search(
        &core,
        &Principal::user("alice"),
        br#"{"Q": "e"}"#,
        CancelToken::with_budget(Duration::ZERO),
    );
    assert_eq!(r.status, 422, "{}", String::from_utf8_lossy(&r.body));
}

/// A snapshot whose `plan()` is slow: pre-ACL work that a wall-time
/// budget must not see (the plan reads postings of every doc, visible or
/// not).
#[derive(Debug)]
struct SlowPlan(Arc<dyn IndexSnapshot>, Duration);

impl IndexSnapshot for SlowPlan {
    fn internal_generation(&self) -> u64 {
        self.0.internal_generation()
    }
    fn content_rules(&self) -> &lanternfish_core::SkipRules {
        self.0.content_rules()
    }
    fn repos(&self) -> &[RepoInfo] {
        self.0.repos()
    }
    fn refs(&self) -> &[RefInfo] {
        self.0.refs()
    }
    fn repo_by_id(&self, id: &str) -> Option<u32> {
        self.0.repo_by_id(id)
    }
    fn ref_by_name(&self, repo: u32, full: &str) -> Option<u32> {
        self.0.ref_by_name(repo, full)
    }
    fn plan(&self, q: &Query) -> anyhow::Result<Plan> {
        std::thread::sleep(self.1);
        self.0.plan(q)
    }
    fn docs_of_refs(&self, refs: &RoaringBitmap) -> anyhow::Result<Arc<RoaringBitmap>> {
        self.0.docs_of_refs(refs)
    }
    fn content(&self, doc: DocId) -> anyhow::Result<&[u8]> {
        self.0.content(doc)
    }
    fn expander(&self) -> anyhow::Result<Box<dyn OccExpander + '_>> {
        self.0.expander()
    }
    fn path(&self, path_id: u32) -> anyhow::Result<&str> {
        self.0.path(path_id)
    }
    fn group_order_key(&self, occ: Occ) -> anyhow::Result<(u32, u32)> {
        self.0.group_order_key(occ)
    }
    fn blob_key(&self, doc: DocId) -> anyhow::Result<BlobKey> {
        self.0.blob_key(doc)
    }
    fn doc_of_blob(&self, key: &BlobKey) -> Option<DocId> {
        self.0.doc_of_blob(key)
    }
    fn lookup(&self, ref_id: u32, path: &str) -> anyhow::Result<Option<DocId>> {
        self.0.lookup(ref_id, path)
    }
}

/// `MaxWallTime` runs from the ACL intersection, not from receipt:
/// planning over postings the caller cannot see takes longer than the
/// budget and still never decides 200 vs `budget` (review finding: a
/// server-measured bit about hidden content per query).
#[test]
fn max_wall_time_runs_post_acl_only() {
    let clock = Arc::new(ManualClock::fixed());
    let core = Core::with_config(
        Arc::new(StaticSource::new(Arc::new(SlowPlan(
            fixture().snap.clone(),
            Duration::from_millis(400),
        )))),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig::default(),
    );
    let call = |wall_ns: u64| {
        let body = json!({
            "Q": "case:yes (repo:\"^fixtures/alpha$\") content:\"health\"",
            "Opts": {"MaxWallTime": wall_ns},
        })
        .to_string();
        let r = zoekt_api::api_search(
            &core,
            &Principal::user("alice"),
            body.as_bytes(),
            // As the transport builds it: at receipt, before any work.
            zoekt_api::cancel_token(body.as_bytes()),
        );
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        (r.status, v)
    };
    let (status, v) = call(200_000_000);
    assert_eq!(status, 200, "{v}");
    assert!(v["Result"]["FileCount"].as_u64().unwrap() > 0, "{v}");
    assert!(v.get("Lanternfish").is_none(), "{v}");
    // A budget that is over at the first per-document check still cuts.
    let (status, v) = call(1);
    assert_eq!(status, 422, "{v}");
    assert!(
        v["Lanternfish"]["skipped"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["reason"] == "budget"),
        "{v}"
    );
}

#[test]
fn refusals() {
    let core = core(Budgets::default());
    for (body, status, needle) in [
        (
            json!({"Q": "e", "Opts": {"ChunkMatches": true}}),
            400,
            "ChunkMatches",
        ),
        (json!({"Q": "select:repo e"}), 400, "select:"),
        // D63 item 6: Zoekt has no `rev:`, and the endpoint has no `refs`.
        (
            json!({"Q": "rev:main e"}),
            400,
            "invalid_query: rev: is not supported on /api/search (drop the rev: term: ",
        ),
        (
            json!({"Q": "(rev:main or rev:heads/*) rev:!tags/* e"}),
            400,
            "invalid_query: rev: is not supported on /api/search (drop the rev: term: ",
        ),
        (
            json!({"Q": "branch:main e"}),
            400,
            "unsupported_query: `branch:` is not in the query subset (use rev: with a ref name or glob",
        ),
        (
            json!({"Q": "b:main e"}),
            400,
            "unsupported_query: `b:` is not in the query subset (use rev: with a ref name or glob",
        ),
        (json!({"Opts": {}}), 400, "Q"),
        (
            json!({"Q": "e", "Opts": {"MaxDocDisplayCount": -1}}),
            400,
            "invalid_argument",
        ),
        (json!({"Q": "\"(unclosed\""}), 400, "invalid_query"),
        (json!([1]), 400, "invalid_argument"),
    ] {
        let (r, v) = api(&core, "alice", &body);
        assert_eq!(r.status, status, "{body}: {v}");
        assert!(v["Error"].as_str().unwrap().contains(needle), "{body}: {v}");
        assert!(v.get("Result").is_none());
    }
    // R31 (D69), and R6's L3 and L4: the whole error text, exactly. Every
    // R31 name comes from the parser's own table.
    use lanternfish_server::qs::{RESERVED, Reserved};
    let lead = |t: &str| format!("to search for this text, write `\"{t}\"`");
    let context = |t: &str| {
        format!(
            "unsupported_query: `context:` is not in the query subset ({}; search contexts are \
             not available, so otherwise drop the term and name the repos with repo: terms, or \
             with scope.repos and refs where the call has them)",
            lead(t)
        )
    };
    let commit = |n: &str, t: &str| {
        format!(
            "unsupported_query: `{n}:` is not in the query subset ({}; commit and diff search \
             is not available on this server's tool set; otherwise drop the term \
             (compare_revisions lists the changes between two refs))",
            lead(t)
        )
    };
    let mut exact: Vec<(String, String)> = Vec::new();
    for (name, kind) in RESERVED {
        let t = format!("{name}:fix");
        match kind {
            Reserved::Context => exact.push((format!("{t} e"), context(&t))),
            // The rewrite keeps the `-` (backlog R60).
            Reserved::Commit => exact.push((
                format!("e -{t}"),
                commit(name, &t).replacen("write `\"", "write `-\"", 1),
            )),
            _ => {}
        }
    }
    assert_eq!(exact.len(), 10);
    for (q, want) in [
        ("type:diff e", commit("type", "type:diff")),
        ("t:commit e", commit("t", "t:commit")),
        ("m:oMath", commit("m", "m:oMath")),
        (
            "type:file e",
            "unsupported_query: `type:` is not in the query subset (use mode: \"files\" \
             (type:file) or mode: \"repo_counts\" (type:repo))"
                .to_string(),
        ),
        (
            "Repo:alpha e",
            "unsupported_query: `Repo:` is not a field (to search for this text, write \
             `\"Repo:alpha\"`; field names are lower-case, so for the field write `repo:`)"
                .to_string(),
        ),
        // The hint does not send the caller to a `rev:` this endpoint
        // refuses.
        (
            "Rev:main e",
            "unsupported_query: `Rev:` is not a field (to search for this text, write \
             `\"Rev:main\"`; field names are lower-case, and the field is `rev:` where the call \
             takes it (search_code and explain_query; elsewhere the refs are the call's own))"
                .to_string(),
        ),
        (
            "repo:^fixtures/[a-z]+$@v1.0 e",
            "unsupported_query: `repo:^fixtures/[a-z]+$@v1.0` names a revision (name the \
             revision apart from repo: (search_code takes a `rev:` term or the refs parameter); \
             to match a repo id that contains `@`, write it as `[@]`)"
                .to_string(),
        ),
    ] {
        exact.push((q.to_string(), want));
    }
    for (q, want) in &exact {
        let (r, v) = api(&core, "alice", &json!({"Q": q}));
        assert_eq!(r.status, 400, "{q}: {v}");
        assert_eq!(v["Error"].as_str(), Some(want.as_str()), "{q}");
        assert!(v.get("Result").is_none());
    }
    // In quotes each term is text, and so is an R31 name with a second
    // colon or no value: a complete answer. (`tests/search_migrated.rs`
    // shows these finding real lines.)
    let mut text: Vec<String> = RESERVED
        .iter()
        .filter(|(_, k)| k.needs_value())
        .flat_map(|(n, _)| {
            [
                format!("\"{n}:fix\""),
                format!("{n}::Kind"),
                format!("{n}: e"),
            ]
        })
        .collect();
    for q in [
        "\"type:diff\"",
        "\"type:commit\"",
        "\"Repo:alpha\"",
        "\"alpha@main\"",
        "File::open",
        "(e or File:)",
    ] {
        text.push(q.to_string());
    }
    for q in &text {
        // Rescoped (R107): edge's file at a non-UTF-8 path matches `e`.
        let q = &format!("{q} {}", non_utf8::NOT_EDGE);
        let (r, v) = api(&core, "alice", &json!({"Q": q}));
        assert_eq!(r.status, 200, "{q}: {v}");
        assert!(v.get("Error").is_none(), "{q}: {v}");
    }
}

// ------------------------------------------- context lines (D47 item 2)

/// The whole lines of a group's file at the pinned snapshot, lossy as the
/// endpoint sends them.
fn file_lines(repo: &str, rf: &str, path: &str) -> Vec<String> {
    let snap = &fixture().snap;
    let r = snap.repo_by_id(repo).unwrap();
    let f = snap.ref_by_name(r, rf).unwrap();
    let doc = snap.lookup(f, path).unwrap().unwrap();
    lanternfish_core::split_lines(snap.content(doc).unwrap())
        .map(|(_, l)| String::from_utf8_lossy(l).into_owned())
        .collect()
}

/// Zoekt's `Before`/`After` (`index/contentprovider.go`): the `n` whole
/// lines either side, clipped at the ends, matching lines included, each
/// with its newline.
fn window(lines: &[String], no: u64, n: usize) -> (String, String) {
    let i = no as usize - 1;
    let join = |r: std::ops::Range<usize>| -> String {
        lines[r].iter().map(|l| format!("{l}\n")).collect()
    };
    (
        join(i.saturating_sub(n)..i),
        join((i + 1).min(lines.len())..(i + 1 + n).min(lines.len())),
    )
}

#[test]
fn num_context_lines_are_zoekts_before_and_after() {
    let core = core(Budgets::default());
    let mut checked = 0;
    let mut clipped = 0;
    let mut holds_a_match = 0;
    for query in battery() {
        let Some(s) = lanternfish_harness::zoekt::zoekt_query(&query) else {
            continue;
        };
        let s = off_edge(&query, s);
        let (_, plain) = api(&core, "alice", &json!({"Q": s, "Opts": {}}));
        // 0 is the default, byte for byte, with no Before/After at all.
        let (r0, v0) = api(
            &core,
            "alice",
            &json!({"Q": s, "Opts": {"NumContextLines": 0}}),
        );
        assert_eq!(r0.status, 200);
        assert_eq!(v0, plain, "{s}");
        assert!(!r0.body.windows(8).any(|w| w == b"\"Before\""), "{s}");
        assert_eq!(r0.log_args.get("NumContextLines"), None);
        for n in [1usize, 2, 5] {
            let (r, v) = api(
                &core,
                "alice",
                &json!({"Q": s, "Opts": {"NumContextLines": n}}),
            );
            assert_eq!(r.status, 200, "{s} n={n}: {v}");
            assert_eq!(r.log_args["NumContextLines"], json!(n));
            // The same files, lines and counts as without context.
            assert_eq!(api_rows(&v), api_rows(&plain), "{s} n={n}");
            assert_eq!(v["Result"]["FileCount"], plain["Result"]["FileCount"]);
            assert_eq!(v["Result"]["MatchCount"], plain["Result"]["MatchCount"]);
            for f in v["Result"]["Files"].as_array().unwrap() {
                let lines = file_lines(
                    f["Repository"].as_str().unwrap(),
                    f["Branches"][0].as_str().unwrap(),
                    f["FileName"].as_str().unwrap(),
                );
                let matched: BTreeSet<u64> = f["LineMatches"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|l| l["LineNumber"].as_u64().unwrap())
                    .collect();
                for l in f["LineMatches"].as_array().unwrap() {
                    let no = l["LineNumber"].as_u64().unwrap();
                    let (b, a) = window(&lines, no, n);
                    let got_b = String::from_utf8(b64_decode(l["Before"].as_str().unwrap()));
                    let got_a = String::from_utf8(b64_decode(l["After"].as_str().unwrap()));
                    assert_eq!(got_b.unwrap(), b, "{s} n={n} line {no}");
                    assert_eq!(got_a.unwrap(), a, "{s} n={n} line {no}");
                    checked += 1;
                    clipped += usize::from((no as usize) <= n || no as usize + n > lines.len());
                    holds_a_match += usize::from(
                        (no.saturating_sub(n as u64)..=no + n as u64)
                            .any(|x| x != no && matched.contains(&x)),
                    );
                }
            }
        }
    }
    assert!(checked > 100, "{checked}");
    assert!(
        clipped > 0 && holds_a_match > 0,
        "{clipped} {holds_a_match}"
    );
}

#[test]
fn num_context_lines_out_of_range_are_refused() {
    let core = core(Budgets::default());
    for bad in [json!(6), json!(-1), json!(100), json!("2"), json!(1.5)] {
        let body = json!({"Q": "e", "Opts": {"NumContextLines": bad}});
        let (r, v) = api(&core, "alice", &body);
        assert_eq!(r.status, 400, "{body}: {v}");
        assert!(
            v["Error"].as_str().unwrap().starts_with("invalid_argument"),
            "{v}"
        );
        assert!(v.get("Result").is_none());
    }
    // A k stop with context is still the requested-stop 200.
    let (r, v) = api(
        &core,
        "alice",
        // Rescoped (R107): edge's file at a non-UTF-8 path matches "e".
        &json!({"Q": "case:no content:\"e\" -repo:^fixtures/edge$", "Opts": {"MaxDocDisplayCount": 1, "NumContextLines": 5}}),
    );
    assert_eq!(r.status, 200, "{v}");
    assert_eq!(v["Result"]["FileCount"], json!(2));
    assert!(v["Result"]["Files"][0]["LineMatches"][0]["After"].is_string());
}

/// A snapshot whose `content` sleeps from call `after + 1` on: the run's
/// own reads are fast, the context reads after it slow.
#[derive(Debug)]
struct SlowAfter {
    inner: Arc<dyn IndexSnapshot>,
    after: usize,
    calls: std::sync::atomic::AtomicUsize,
    sleep: Duration,
}

impl IndexSnapshot for SlowAfter {
    fn internal_generation(&self) -> u64 {
        self.inner.internal_generation()
    }
    fn content_rules(&self) -> &lanternfish_core::SkipRules {
        self.inner.content_rules()
    }
    fn repos(&self) -> &[RepoInfo] {
        self.inner.repos()
    }
    fn refs(&self) -> &[RefInfo] {
        self.inner.refs()
    }
    fn repo_by_id(&self, id: &str) -> Option<u32> {
        self.inner.repo_by_id(id)
    }
    fn ref_by_name(&self, repo: u32, full: &str) -> Option<u32> {
        self.inner.ref_by_name(repo, full)
    }
    fn plan(&self, q: &Query) -> anyhow::Result<Plan> {
        self.inner.plan(q)
    }
    fn docs_of_refs(&self, refs: &RoaringBitmap) -> anyhow::Result<Arc<RoaringBitmap>> {
        self.inner.docs_of_refs(refs)
    }
    fn content(&self, doc: DocId) -> anyhow::Result<&[u8]> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n >= self.after {
            std::thread::sleep(self.sleep);
        }
        self.inner.content(doc)
    }
    fn expander(&self) -> anyhow::Result<Box<dyn OccExpander + '_>> {
        self.inner.expander()
    }
    fn path(&self, path_id: u32) -> anyhow::Result<&str> {
        self.inner.path(path_id)
    }
    fn group_order_key(&self, occ: Occ) -> anyhow::Result<(u32, u32)> {
        self.inner.group_order_key(occ)
    }
    fn blob_key(&self, doc: DocId) -> anyhow::Result<BlobKey> {
        self.inner.blob_key(doc)
    }
    fn doc_of_blob(&self, key: &BlobKey) -> Option<DocId> {
        self.inner.doc_of_blob(key)
    }
    fn lookup(&self, ref_id: u32, path: &str) -> anyhow::Result<Option<DocId>> {
        self.inner.lookup(ref_id, path)
    }
}

/// A deadline while context lines are read is the `budget` 422, never a
/// 200 with lines missing their context (D47 item 2).
#[test]
fn a_deadline_while_reading_context_is_the_budget_422() {
    // Rescoped (R107): edge's file at a non-UTF-8 path matches "e".
    let q = "case:no content:\"e\" -repo:^fixtures/edge$";
    let run = |after: usize, n: usize| {
        let snap = Arc::new(SlowAfter {
            inner: fixture().snap.clone(),
            after,
            calls: Default::default(),
            sleep: Duration::from_millis(1500),
        });
        let clock = Arc::new(ManualClock::fixed());
        let core = Core::with_config(
            Arc::new(StaticSource::new(snap.clone())),
            Arc::new(AllVisible::new(clock.now())),
            clock,
            CoreConfig::default(),
        );
        let body = json!({"Q": q, "Opts": {"MaxWallTime": 1_000_000_000u64, "NumContextLines": n}})
            .to_string();
        let r = zoekt_api::api_search(
            &core,
            &Principal::user("alice"),
            body.as_bytes(),
            zoekt_api::cancel_token(body.as_bytes()),
        );
        let v: Value = serde_json::from_slice(&r.body).unwrap();
        (
            r.status,
            v,
            snap.calls.load(std::sync::atomic::Ordering::SeqCst),
        )
    };
    // The run's own reads, counted without context and never slow.
    let (status, v, reads) = run(usize::MAX, 0);
    assert_eq!(status, 200, "{v}");
    assert!(v["Result"]["Files"].as_array().unwrap().len() > 1);
    // Every read after them sleeps past the deadline.
    let (status, v, _) = run(reads, 2);
    assert_eq!(status, 422, "{v}");
    assert!(v.get("Result").is_none(), "{v}");
    assert!(
        v["Error"]
            .as_str()
            .unwrap()
            .starts_with("incomplete: budget"),
        "{v}"
    );
    let sk = v["Lanternfish"]["skipped"].as_array().unwrap();
    assert!(
        sk.iter().any(|e| e["reason"] == "budget"
            && e["suggested"]["param"] == "NumContextLines"
            && e["suggested"]["hint"] == zoekt_api::CONTEXT_BUDGET_HINT),
        "{v}"
    );
}

// ----------------------------------------------------- partial results

/// A repo id the pending views below list as visible and not indexed yet.
const NEW: &str = "fixtures/new";

/// `AllVisible` plus a pending view (the daemon builds one from its store;
/// here by hand, every entry visible to every principal).
#[derive(Debug)]
struct Pending {
    inner: AllVisible,
    pending: PendingView,
    perm_stale: Option<PermStale>,
}

impl Visibility for Pending {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        Ok(self
            .inner
            .view(p, snap)?
            .with_pending(snap, self.pending.clone())
            .with_freshness(0, self.perm_stale.clone()))
    }
}

/// [`NEW`] visible and not indexed yet, 300 s behind.
fn not_indexed_view() -> PendingView {
    PendingView {
        unindexed_repos: BTreeSet::from([NEW.to_string()]),
        lag_s: [(NEW.to_string(), 300)].into_iter().collect(),
        ..PendingView::default()
    }
}

fn pending_core(budgets: Budgets, pending: PendingView) -> Core {
    pending_core_with(budgets, pending, None)
}

/// [`pending_core`] whose view also carries a host-level `perm_stale`.
fn view_core(pending: PendingView, perm_stale: Option<PermStale>) -> Core {
    pending_core_with(Budgets::default(), pending, perm_stale)
}

fn pending_core_with(
    budgets: Budgets,
    pending: PendingView,
    perm_stale: Option<PermStale>,
) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        Arc::new(Pending {
            inner: AllVisible::new(clock.now()),
            pending,
            perm_stale,
        }),
        clock,
        CoreConfig {
            budgets,
            ..Default::default()
        },
    )
}

/// `tests/golden/api_search/<name>.txt`: the status, a newline, the body
/// bytes exactly, a newline. Captured from the error-mode `render` before
/// partial results existed; `LANTERNFISH_BLESS=1` rewrites them.
fn check_api_golden(name: &str, status: u16, body: &[u8]) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/api_search");
    let path = dir.join(format!("{name}.txt"));
    let mut actual = format!("{status}\n").into_bytes();
    actual.extend_from_slice(body);
    actual.push(b'\n');
    if std::env::var_os("LANTERNFISH_BLESS").is_some_and(|v| v == "1") {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, &actual).unwrap();
        return;
    }
    let want = std::fs::read(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; bless it with LANTERNFISH_BLESS=1", path.display()));
    assert!(
        want == actual,
        "{name}: error mode must answer byte for byte as before partial results; live:\n{}",
        String::from_utf8_lossy(&actual)
    );
}

/// [`core`] over [`NoNonUtf8`] trees (rescoped, R107; test-only).
fn frozen(budgets: Budgets) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    Core::with_config(
        Arc::new(StaticSource::new(fixture().snap.clone())),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig {
            budgets,
            trees: Some(Arc::new(NoNonUtf8::default())),
            ..Default::default()
        },
    )
}

/// The error-mode cases: (golden name, core, body).
///
/// Rescoped (R107, design decision): these goldens test the budget
/// cut, the k stop and the not-indexed 422, not skip disclosure. Their
/// broad `e` matches edge's `bad-\xff.txt`, so they run over
/// [`NoNonUtf8`] trees; that 422 is
/// `a_matching_non_utf8_path_is_a_422_never_an_empty_200`, and
/// `the_golden_rescope_hides_only_the_non_utf8_file` shows the wrapper
/// hides that one file and nothing else.
fn error_mode_cases() -> Vec<(&'static str, Core, Value)> {
    let tight = Budgets {
        verify_bytes_batch: 64,
        ..Budgets::default()
    };
    vec![
        (
            "complete_200",
            frozen(Budgets::default()),
            json!({"Q": "case:yes content:\"health\"", "Opts": {}}),
        ),
        (
            "k_stop_200",
            frozen(Budgets::default()),
            json!({"Q": "case:no content:\"e\"", "Opts": {"MaxDocDisplayCount": 2}}),
        ),
        ("budget_422", frozen(tight), json!({"Q": "e", "Opts": {}})),
        (
            "not_indexed_422",
            pending_core(Budgets::default(), not_indexed_view()),
            json!({"Q": "case:yes content:\"health\"", "Opts": {}}),
        ),
    ]
}

/// R107: on the real trees each rescoped golden case answers as over
/// [`NoNonUtf8`] plus exactly edge's one `non_utf8_path` entry (the 422
/// when the query matches it), and byte for byte the same when it does
/// not: the rescope hides the marker file and nothing else.
#[test]
fn the_golden_rescope_hides_only_the_non_utf8_file() {
    let tight = Budgets {
        verify_bytes_batch: 64,
        ..Budgets::default()
    };
    for (name, budgets, body, hit) in [
        (
            "complete_200",
            Budgets::default(),
            json!({"Q": "case:yes content:\"health\"", "Opts": {}}),
            false,
        ),
        (
            "k_stop_200",
            Budgets::default(),
            json!({"Q": "case:no content:\"e\"", "Opts": {"MaxDocDisplayCount": 2}}),
            true,
        ),
        ("budget_422", tight, json!({"Q": "e", "Opts": {}}), true),
    ] {
        let (rw, vw) = api(&frozen(budgets), "alice", &body);
        let (r, v) = api(&core(budgets), "alice", &body);
        if !hit {
            assert_eq!((r.status, &r.body), (rw.status, &rw.body), "{name}");
            continue;
        }
        assert_eq!(r.status, 422, "{name}: {v}");
        let entries = |v: &Value| -> Vec<Value> {
            v["Lanternfish"]["skipped"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        };
        let (real, wrapped) = (entries(&v), entries(&vw));
        let extra: Vec<&Value> = real.iter().filter(|e| !wrapped.contains(e)).collect();
        assert_eq!(extra.len(), 1, "{name}: {v}");
        assert_eq!(
            non_utf8::entries(&Value::Array(extra.into_iter().cloned().collect())),
            non_utf8::want(true),
            "{name}"
        );
        assert!(wrapped.iter().all(|e| real.contains(e)), "{name}: {v}");
    }
}

/// Error mode (the default) answers byte for byte as before partial
/// results existed: with no option, with `Opts.Lanternfish.Partial =
/// "error"` and with `?partial=error`.
#[test]
fn error_mode_is_byte_identical_to_main() {
    for (name, core, body) in error_mode_cases() {
        let r = zoekt_api::api_search(
            &core,
            &Principal::user("alice"),
            body.to_string().as_bytes(),
            CancelToken::new(),
        );
        check_api_golden(name, r.status, &r.body);
        let mut explicit = body.clone();
        explicit["Opts"]["Lanternfish"] = json!({"Partial": "error"});
        let r = zoekt_api::api_search(
            &core,
            &Principal::user("alice"),
            explicit.to_string().as_bytes(),
            CancelToken::new(),
        );
        check_api_golden(name, r.status, &r.body);
    }
}

fn pol(on_incomplete: PartialMode, allow_partial_request: bool) -> ApiSearchPolicy {
    ApiSearchPolicy {
        on_incomplete,
        allow_partial_request,
    }
}

/// One `/api/search` request with a URI query and a policy.
fn api_with(
    core: &Core,
    body: &Value,
    query: Option<&str>,
    policy: &ApiSearchPolicy,
) -> (ApiReply, Value) {
    let r = zoekt_api::api_search_with(
        core,
        &Principal::user("alice"),
        body.to_string().as_bytes(),
        query,
        policy,
        CancelToken::new(),
    );
    let v = serde_json::from_slice(&r.body).unwrap();
    (r, v)
}

/// `body` with `Opts.Lanternfish.Partial = mode`.
fn with_partial(body: &Value, mode: &str) -> Value {
    let mut b = body.clone();
    b["Opts"]["Lanternfish"] = json!({"Partial": mode});
    b
}

const HEALTH: &str = "case:yes content:\"health\"";

fn health() -> Value {
    json!({"Q": HEALTH, "Opts": {}})
}

/// `(reason, repo)` of each `Lanternfish.skipped` entry.
fn skips(v: &Value) -> Vec<(String, Option<String>)> {
    v["Lanternfish"]["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["reason"].as_str().unwrap().to_string(),
                s["scope"]["repo"].as_str().map(str::to_string),
            )
        })
        .collect()
}

/// Error mode also answers byte for byte as before through `?partial=error`,
/// through both sources agreeing, and when a request is stricter than a
/// `disclose` default.
#[test]
fn error_mode_is_byte_identical_through_every_spelling() {
    for (name, core, body) in error_mode_cases() {
        let explicit = with_partial(&body, "error");
        for (b, q, p) in [
            (&body, Some("partial=error"), pol(PartialMode::Error, true)),
            (
                &body,
                Some("x=1&partial=error"),
                pol(PartialMode::Error, false),
            ),
            (
                &explicit,
                Some("partial=error"),
                pol(PartialMode::Error, true),
            ),
            (&explicit, None, pol(PartialMode::Disclose, true)),
            (
                &body,
                Some("partial=error"),
                pol(PartialMode::Disclose, false),
            ),
            (&body, None, pol(PartialMode::Error, false)),
        ] {
            let (r, _) = api_with(&core, b, q, &p);
            check_api_golden(name, r.status, &r.body);
            assert_eq!(r.log_args["Partial"], "error", "{name} {q:?} {p:?}");
        }
    }
}

/// Rows 1–12 of the design's resolution table, each through the body and
/// through the query parameter, on a view with an in-scope repo that is
/// not indexed yet: the effective mode decides 422 vs 200, a refused
/// relaxation is 400, and the log records the effective mode.
#[test]
fn resolution_table() {
    use PartialMode::{Disclose, Error};
    let core = pending_core(Budgets::default(), not_indexed_view());
    // (default, allow, requested, effective; None = refused).
    let rows: [(PartialMode, bool, Option<PartialMode>, Option<PartialMode>); 12] = [
        (Error, true, None, Some(Error)),
        (Error, true, Some(Error), Some(Error)),
        (Error, true, Some(Disclose), Some(Disclose)),
        (Error, false, None, Some(Error)),
        (Error, false, Some(Error), Some(Error)),
        (Error, false, Some(Disclose), None),
        (Disclose, true, None, Some(Disclose)),
        (Disclose, true, Some(Error), Some(Error)),
        (Disclose, true, Some(Disclose), Some(Disclose)),
        (Disclose, false, None, Some(Disclose)),
        (Disclose, false, Some(Error), Some(Error)),
        (Disclose, false, Some(Disclose), Some(Disclose)),
    ];
    for (i, (on, allow, req, want)) in rows.into_iter().enumerate() {
        let p = pol(on, allow);
        let spellings: Vec<(Value, Option<String>)> = match req {
            None => vec![(health(), None)],
            Some(m) => vec![
                (with_partial(&health(), m.as_str()), None),
                (health(), Some(format!("partial={}", m.as_str()))),
            ],
        };
        for (body, q) in spellings {
            let (r, v) = api_with(&core, &body, q.as_deref(), &p);
            let row = i + 1;
            match want {
                None => {
                    assert_eq!(r.status, 400, "row {row}: {v}");
                    let e = v["Error"].as_str().unwrap();
                    assert!(
                        e.starts_with("invalid_argument: partial results are not enabled"),
                        "{e}"
                    );
                    assert!(r.log_args.get("Partial").is_none(), "row {row}");
                    assert_eq!(r.outcome.error, Some("invalid_argument"));
                }
                Some(Error) => {
                    assert_eq!(r.status, 422, "row {row}: {v}");
                    assert_eq!(r.log_args["Partial"], "error", "row {row}");
                }
                Some(Disclose) => {
                    assert_eq!(r.status, 200, "row {row}: {v}");
                    assert_eq!(v["Lanternfish"]["complete"], json!(false), "row {row}");
                    assert_eq!(r.log_args["Partial"], "disclose", "row {row}");
                }
            }
        }
    }
}

/// Row 6 is a function of the request and the configuration only: the
/// same 400, byte for byte, whether the answer would have been complete
/// or not.
#[test]
fn refused_relaxation_is_data_free() {
    let p = pol(PartialMode::Error, false);
    let body = with_partial(&health(), "disclose");
    let complete = core(Budgets::default());
    let short = pending_core(Budgets::default(), not_indexed_view());
    let tight = core(Budgets {
        verify_bytes_batch: 64,
        ..Budgets::default()
    });
    let (a, _) = api_with(&complete, &body, None, &p);
    let (b, _) = api_with(&short, &body, None, &p);
    let (c, _) = api_with(
        &tight,
        &json!({"Q": "e", "Opts": {"Lanternfish": {"Partial": "disclose"}}}),
        None,
        &p,
    );
    assert_eq!(a.status, 400);
    assert_eq!(a.body, b.body);
    assert_eq!(a.body, c.body);
    let (d, _) = api_with(&complete, &health(), Some("partial=disclose"), &p);
    assert_eq!(d.body, a.body);
}

/// Rows 13–14: body and query agreeing is that value; disagreeing is a
/// 400 under every configuration, before any index work.
#[test]
fn body_and_query_conflict_and_agreement() {
    let core = pending_core(Budgets::default(), not_indexed_view());
    for on in [PartialMode::Error, PartialMode::Disclose] {
        for allow in [true, false] {
            let p = pol(on, allow);
            for (b, q) in [("error", "disclose"), ("disclose", "error")] {
                let (r, v) = api_with(
                    &core,
                    &with_partial(&health(), b),
                    Some(&format!("partial={q}")),
                    &p,
                );
                assert_eq!(r.status, 400, "{v}");
                assert!(v["Error"].as_str().unwrap().contains("disagree"), "{v}");
                assert!(r.log_args.get("Partial").is_none());
            }
            let (r, _) = api_with(
                &core,
                &with_partial(&health(), "error"),
                Some("partial=error"),
                &p,
            );
            assert_eq!(r.status, 422);
            let (r, _) = api_with(
                &core,
                &with_partial(&health(), "disclose"),
                Some("partial=disclose"),
                &p,
            );
            let refused = on == PartialMode::Error && !allow;
            assert_eq!(r.status, if refused { 400 } else { 200 });
        }
    }
}

/// Rows 15–16: an unknown, empty, `null`, non-string or repeated value and
/// an unknown key in our namespace are 400, never a silent default. Other
/// query parameters stay ignored, even malformed ones.
#[test]
fn unknown_values_are_400() {
    let core = core(Budgets::default());
    let p = ApiSearchPolicy::default();
    for lf in [
        json!({"Partial": "Disclose"}),
        json!({"Partial": "ERROR"}),
        json!({"Partial": ""}),
        json!({"Partial": null}),
        json!({"Partial": 1}),
        json!({"Partial": ["disclose"]}),
        json!({"partial": "disclose"}),
        json!({"Partal": "disclose"}),
        json!({"Partial": "disclose", "Extra": 1}),
        json!(null),
        json!("disclose"),
        json!([]),
    ] {
        let body = json!({"Q": HEALTH, "Opts": {"Lanternfish": lf}});
        let (r, v) = api_with(&core, &body, None, &p);
        assert_eq!(r.status, 400, "{lf}: {v}");
        assert!(
            v["Error"].as_str().unwrap().starts_with("invalid_argument"),
            "{v}"
        );
        assert!(v.get("Result").is_none());
        assert!(r.log_args.get("Partial").is_none());
    }
    for q in [
        "partial=",
        "partial",
        "partial=Disclose",
        "partial=disclose%20",
        "partial=error&partial=error",
        "partial=disclose&p%61rtial=disclose",
        "partial=%ZZ",
        "partial=%FF",
    ] {
        let (r, v) = api_with(&core, &health(), Some(q), &p);
        assert_eq!(r.status, 400, "{q}: {v}");
        assert!(
            v["Error"].as_str().unwrap().starts_with("invalid_argument"),
            "{v}"
        );
    }
    // Other parameters are not read; a percent-encoded name is `partial`.
    for (q, mode) in [
        ("foo=%ZZ&partial=disclose", "disclose"),
        ("p%61rtial=disclose", "disclose"),
        ("&&Partial=nonsense&x", "error"),
        ("", "error"),
    ] {
        let (r, v) = api_with(&core, &health(), Some(q), &p);
        assert_eq!(r.status, 200, "{q}: {v}");
        assert_eq!(r.log_args["Partial"], mode, "{q}");
    }
    // An empty `Lanternfish` object names no mode.
    let (r, v) = api_with(
        &core,
        &json!({"Q": HEALTH, "Opts": {"Lanternfish": {}}}),
        None,
        &p,
    );
    assert_eq!(r.status, 200, "{v}");
    assert!(v.get("Lanternfish").is_none());
}

/// Disclose: an in-scope repo that is not indexed yet is a 200 with the
/// served files, `complete: false`, the skip, `ShardsSkipped: 1` and the
/// lag.
#[test]
fn disclose_not_indexed_in_scope_is_200_with_skip() {
    let core = pending_core(Budgets::default(), not_indexed_view());
    let plain = self::core(Budgets::default());
    let (r, v) = api_with(
        &core,
        &with_partial(&health(), "disclose"),
        None,
        &ApiSearchPolicy::default(),
    );
    assert_eq!(r.status, 200, "{v}");
    let (_, want) = api(&plain, "alice", &health());
    assert_eq!(v["Result"]["Files"], want["Result"]["Files"]);
    assert!(!v["Result"]["Files"].as_array().unwrap().is_empty());
    assert_eq!(v["Result"]["FileCount"], want["Result"]["FileCount"]);
    assert_eq!(v["Result"]["ShardsSkipped"], json!(1));
    assert_eq!(v["Result"]["FilesSkipped"], json!(0));
    assert_eq!(v["Result"]["FilesSkippedDueToCancellation"], json!(0));
    let lf = &v["Lanternfish"];
    assert_eq!(lf["complete"], json!(false));
    assert_eq!(lf["truncation"], Value::Null);
    assert_eq!(lf["index_lag_s"], json!(300));
    assert_eq!(
        skips(&v),
        vec![("ref_not_indexed".to_string(), Some(NEW.to_string()))]
    );
    assert_eq!(r.outcome.complete, Some(false));
    assert_eq!(r.outcome.truncation.as_deref(), Some("ref_not_indexed"));
    assert_eq!(
        r.outcome.rows,
        Some(want["Result"]["Files"].as_array().unwrap().len() as u64)
    );
    // The same by server default.
    let (r2, _) = api_with(&core, &health(), None, &pol(PartialMode::Disclose, false));
    assert_eq!(r2.body, r.body);
}

/// D37 scoping is unchanged: a broken repo outside the query's scope
/// leaves the answer complete in both modes.
#[test]
fn disclose_out_of_scope_broken_repo_is_200_complete() {
    let core = pending_core(Budgets::default(), not_indexed_view());
    let body = json!({"Q": "case:yes (repo:\"^fixtures/alpha$\") content:\"health\"", "Opts": {}});
    let (r, v) = api_with(&core, &body, None, &ApiSearchPolicy::default());
    assert_eq!(r.status, 200, "{v}");
    assert!(v.get("Lanternfish").is_none());
    let (r, v) = api_with(
        &core,
        &body,
        Some("partial=disclose"),
        &ApiSearchPolicy::default(),
    );
    assert_eq!(r.status, 200, "{v}");
    assert_eq!(v["Lanternfish"]["complete"], json!(true));
    assert_eq!(v["Lanternfish"]["skipped"], json!([]));
    assert_eq!(v["Lanternfish"]["truncation"], Value::Null);
    assert_eq!(v["Result"]["ShardsSkipped"], json!(0));
    assert_eq!(r.outcome.complete, Some(true));
    assert_eq!(r.outcome.truncation, None);
}

/// `ShardsSkipped` counts distinct repos over every shortfall entry,
/// before the 50-entry cap; `perm_stale` names no repo; an informational
/// entry is listed but neither short nor counted.
#[test]
fn disclose_shards_skipped_counts_distinct_repos_before_cap() {
    let f = fixture();
    let repos: Vec<String> = f.manifest.repos.iter().map(|r| r.repo_id.clone()).collect();
    assert_eq!(repos.len(), 4);
    let mut pending = PendingView::default();
    for r in &repos {
        let refs = (0..15)
            .map(|i| {
                (
                    format!("refs/heads/p{i:02}"),
                    PendingRef {
                        why: NotIndexed::Indexing,
                        default: false,
                    },
                )
            })
            .collect();
        pending.refs.insert(r.clone(), refs);
        pending.lag_s.insert(r.clone(), 7);
    }
    let core = pending_core(Budgets::default(), pending);
    let disclose = with_partial(&health(), "disclose");
    let (r, v) = api_with(&core, &disclose, None, &ApiSearchPolicy::default());
    assert_eq!(r.status, 200, "{v}");
    assert_eq!(v["Result"]["ShardsSkipped"], json!(4));
    let s = skips(&v);
    assert_eq!(s.len(), meta::MAX_SKIPPED);
    assert_eq!(s.last().unwrap().0, "overflow");
    assert_eq!(v["Lanternfish"]["complete"], json!(false));

    // perm_stale only: short, but no repo to count.
    let core = view_core(
        PendingView::default(),
        Some(PermStale {
            hosts: 1,
            hint: "host h1: sweep overdue".into(),
            wait_only: false,
        }),
    );
    let (r, v) = api_with(&core, &disclose, None, &ApiSearchPolicy::default());
    assert_eq!(r.status, 200, "{v}");
    assert_eq!(v["Lanternfish"]["complete"], json!(false));
    assert_eq!(v["Result"]["ShardsSkipped"], json!(0));
    assert_eq!(skips(&v), vec![("perm_stale".to_string(), None)]);
    let (r, _) = api_with(&core, &health(), None, &ApiSearchPolicy::default());
    assert_eq!(r.status, 422);

    // repo_unavailable only: informational, complete in both modes.
    let gone = PendingView {
        unavailable_repos: [("fixtures/gone".to_string(), Unavailable::Disabled)]
            .into_iter()
            .collect(),
        ..PendingView::default()
    };
    let core = pending_core(Budgets::default(), gone);
    let (r, v) = api_with(&core, &disclose, None, &ApiSearchPolicy::default());
    assert_eq!(r.status, 200, "{v}");
    assert_eq!(v["Lanternfish"]["complete"], json!(true));
    assert_eq!(v["Result"]["ShardsSkipped"], json!(0));
    assert_eq!(
        skips(&v),
        vec![(
            "repo_unavailable".to_string(),
            Some("fixtures/gone".to_string())
        )]
    );
    let (r, v) = api_with(&core, &health(), None, &ApiSearchPolicy::default());
    assert_eq!(r.status, 200, "{v}");
    assert!(v.get("Lanternfish").is_none());
}

/// A `budget` stop the caller did not ask for (byte budget or
/// `MaxWallTime`) is not disclosable: disclose answers the error-mode 422
/// byte for byte, with or without a disclosable skip alongside.
#[test]
fn disclose_budget_is_the_same_422() {
    let tight = Budgets {
        verify_bytes_batch: 64,
        ..Budgets::default()
    };
    let d = pol(PartialMode::Disclose, true);
    let e = ApiSearchPolicy::default();
    for core in [core(tight), pending_core(tight, not_indexed_view())] {
        for body in [
            json!({"Q": "e", "Opts": {}}),
            json!({"Q": "e", "Opts": {"MaxDocDisplayCount": 1000}}),
        ] {
            let (a, v) = api_with(&core, &body, None, &e);
            let (b, _) = api_with(&core, &body, None, &d);
            assert_eq!(a.status, 422, "{v}");
            assert_eq!(a.body, b.body);
            assert_eq!(a.outcome.truncation.as_deref(), Some("budget"));
            assert_eq!(b.outcome.truncation.as_deref(), Some("budget"));
        }
    }
    // An expired deadline.
    for core in [
        core(Budgets::default()),
        pending_core(Budgets::default(), not_indexed_view()),
    ] {
        let run = |p: &ApiSearchPolicy| {
            zoekt_api::api_search_with(
                &core,
                &Principal::user("alice"),
                br#"{"Q": "e"}"#,
                None,
                p,
                CancelToken::with_budget(Duration::ZERO),
            )
        };
        let (a, b) = (run(&e), run(&d));
        assert_eq!(a.status, 422, "{}", String::from_utf8_lossy(&a.body));
        assert_eq!(a.body, b.body);
    }
}

/// A requested k stop plus a disclosable skip: 200, `FileCount` = rows +
/// 1, `truncation: "k_limit"`, `complete: false`, the skip counted. With
/// nothing skipped, the k stop alone is `complete: false` too.
#[test]
fn disclose_k_stop_with_skip() {
    // Rescoped (R107): edge's file at a non-UTF-8 path matches "e".
    let body = json!({"Q": "case:no content:\"e\" -repo:^fixtures/edge$", "Opts": {"MaxDocDisplayCount": 2, "Lanternfish": {"Partial": "disclose"}}});
    let core = pending_core(Budgets::default(), not_indexed_view());
    let (r, v) = api_with(&core, &body, None, &ApiSearchPolicy::default());
    assert_eq!(r.status, 200, "{v}");
    assert_eq!(v["Result"]["Files"].as_array().unwrap().len(), 2);
    assert_eq!(v["Result"]["FileCount"], json!(3));
    assert_eq!(v["Result"]["ShardsSkipped"], json!(1));
    assert_eq!(v["Lanternfish"]["truncation"], "k_limit");
    assert_eq!(v["Lanternfish"]["complete"], json!(false));
    assert_eq!(
        skips(&v),
        vec![("ref_not_indexed".to_string(), Some(NEW.to_string()))]
    );
    assert_eq!(r.outcome.truncation.as_deref(), Some("ref_not_indexed"));

    let plain = self::core(Budgets::default());
    let (r, v) = api_with(&plain, &body, None, &ApiSearchPolicy::default());
    assert_eq!(r.status, 200, "{v}");
    assert_eq!(v["Result"]["FileCount"], json!(3));
    assert_eq!(v["Result"]["ShardsSkipped"], json!(0));
    assert_eq!(v["Lanternfish"]["truncation"], "k_limit");
    assert_eq!(v["Lanternfish"]["complete"], json!(false));
    assert_eq!(v["Lanternfish"]["skipped"], json!([]));
    assert!(v["Lanternfish"].get("index_lag_s").is_none());
    assert_eq!(r.outcome.truncation.as_deref(), Some("k_limit"));
    // The rows are error mode's rows.
    let mut strict = body.clone();
    strict["Opts"]["Lanternfish"] = json!({"Partial": "error"});
    let (_, w) = api_with(&plain, &strict, None, &ApiSearchPolicy::default());
    assert_eq!(v["Result"], w["Result"]);
}

/// The standalone server's flags: the default, a disclose default, a
/// refused relaxation, bad values refusing to start, and the effective
/// mode in the query log.
#[test]
fn served_partial_flags() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    for bad in [
        ["--api-search-on-incomplete", "Disclose"],
        ["--api-search-on-incomplete", "partial"],
        ["--api-search-allow-partial-request", "maybe"],
    ] {
        let out = serve_cmd(
            dir.path(),
            &[&["--listen", "127.0.0.1:0"][..], &bad[..]].concat(),
        )
        .output()
        .unwrap();
        assert!(!out.status.success(), "{bad:?} started");
    }
    let key = dir.path().join("log.key");
    write_private(&key, format!("{}\n", "5a".repeat(32)).as_bytes());
    let auth = bearer(ALICE);
    let h = [("Authorization", auth.as_str())];
    let body = health().to_string();
    let call = |s: &Server, path: &str| {
        let (st, b) = post(&s.addr, path, &h, body.as_bytes());
        (st, serde_json::from_slice::<Value>(&b).unwrap())
    };
    let log_modes = |log: &Path| -> Vec<Value> {
        std::fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap()["args"]["Partial"].clone())
            .collect()
    };

    // Default: error, relaxable per request.
    let log = dir.path().join("q1.log");
    let s = spawn(
        dir.path(),
        &[
            "--listen",
            "127.0.0.1:0",
            "--query-log",
            log.to_str().unwrap(),
            "--query-log-key",
            key.to_str().unwrap(),
        ],
    );
    let (st, v) = call(&s, "/api/search");
    assert_eq!(st, 200);
    assert!(v.get("Lanternfish").is_none());
    let (st, v) = call(&s, "/api/search?partial=disclose");
    assert_eq!(st, 200);
    assert_eq!(v["Lanternfish"]["complete"], json!(true));
    let (st, _) = call(&s, "/api/search?partial=bogus");
    assert_eq!(st, 400);
    drop(s);
    assert_eq!(
        log_modes(&log),
        vec![json!("error"), json!("disclose"), Value::Null]
    );

    // Requests may not relax.
    let s = spawn(
        dir.path(),
        &[
            "--listen",
            "127.0.0.1:0",
            "--api-search-allow-partial-request",
            "false",
        ],
    );
    let (st, v) = call(&s, "/api/search?partial=disclose");
    assert_eq!(st, 400, "{v}");
    assert!(v["Error"].as_str().unwrap().contains("not enabled"));
    let (st, _) = call(&s, "/api/search?partial=error");
    assert_eq!(st, 200);
    drop(s);

    // A disclose default; a request may be stricter.
    let s = spawn(
        dir.path(),
        &[
            "--listen",
            "127.0.0.1:0",
            "--api-search-on-incomplete",
            "disclose",
            "--api-search-allow-partial-request",
            "false",
        ],
    );
    let (st, v) = call(&s, "/api/search");
    assert_eq!(st, 200);
    assert_eq!(v["Lanternfish"]["complete"], json!(true));
    let (st, v) = call(&s, "/api/search?partial=error");
    assert_eq!(st, 200);
    assert!(v.get("Lanternfish").is_none());
    drop(s);
}

// ------------------------------------------------------------------- binary

struct Server {
    child: Child,
    addr: String,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_private(path: &Path, bytes: &[u8]) {
    std::fs::write(path, bytes).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

fn serve_cmd(dir: &Path, extra: &[&str]) -> Command {
    let f = fixture();
    let tokens = dir.join("tokens.json");
    let t = json!({"tokens": [
        {"blake3": token_hash_hex(ALICE), "principal": {"id": "alice", "display": "alice@example.test"}},
        {"blake3": token_hash_hex(BOB), "principal": {"id": "bob", "display": "bob@example.test"}},
    ]});
    write_private(&tokens, t.to_string().as_bytes());
    let mut c = Command::new(env!("CARGO_BIN_EXE_lanternfish-server"));
    c.arg("serve")
        .arg("--manifest")
        .arg(f.dir.path().join("manifest.json"))
        .arg("--index")
        .arg(&f.idx)
        .arg("--tokens")
        .arg(&tokens)
        .args(extra)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    c
}

fn spawn(dir: &Path, extra: &[&str]) -> Server {
    let mut child = serve_cmd(dir, extra).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let addr = line
        .trim()
        .strip_prefix("listening on http://")
        .unwrap_or_else(|| {
            let mut err = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .unwrap();
            panic!("unexpected first line {line:?}: {err}")
        })
        .to_string();
    Server { child, addr }
}

/// POST like the harness's `http::post_json_stream` (HTTP/1.0, one
/// write, `Connection: close`), plus extra headers.
fn post(addr: &str, path: &str, headers: &[(&str, &str)], body: &[u8]) -> (u16, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let mut head = format!(
        "POST {path} HTTP/1.0\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let mut req = head.into_bytes();
    req.extend_from_slice(body);
    s.write_all(&req).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let r = lanternfish_harness::http::parse_response(&raw).unwrap();
    (r.status, r.body)
}

fn bearer(tok: &str) -> String {
    format!("Bearer {tok}")
}

#[test]
fn served_endpoint_and_query_log() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let key_hex = "5a".repeat(32);
    let key = dir.path().join("log.key");
    write_private(&key, format!("{key_hex}\n").as_bytes());
    let log = dir.path().join("query.log");
    let s = spawn(
        dir.path(),
        &[
            "--listen",
            "127.0.0.1:0",
            "--budget-profile",
            "parity",
            "--query-log",
            log.to_str().unwrap(),
            "--query-log-key",
            key.to_str().unwrap(),
        ],
    );
    let mode = std::fs::metadata(&log).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    // No token, a wrong token: the uniform 401, before the body.
    let body = br#"{"Q": "e"}"#;
    assert_eq!(post(&s.addr, "/api/search", &[], body).0, 401);
    let wrong = bearer("tok-nobody-000000000");
    assert_eq!(
        post(&s.addr, "/api/search", &[("Authorization", &wrong)], body).0,
        401
    );

    // The served bytes equal the in-process answer (parity budgets).
    let local = core(Budgets::parity());
    let auth = bearer(ALICE);
    let mut texts = BTreeSet::new();
    let mut n_calls = 0;
    let mut asked = String::new();
    for query in &battery() {
        let Some(qs) = lanternfish_harness::zoekt::zoekt_query(query) else {
            continue;
        };
        let qs = off_edge(query, qs);
        asked.push_str(&qs);
        asked.push('\n');
        let req = json!({"Q": qs, "Opts": {"MaxWallTime": 60_000_000_000u64}});
        let (st, b) = post(
            &s.addr,
            "/api/search",
            &[("Authorization", &auth)],
            req.to_string().as_bytes(),
        );
        n_calls += 1;
        let (r, v) = api(&local, "alice", &req);
        assert_eq!(st, r.status);
        assert_eq!(st, 200);
        assert_eq!(b, r.body, "{qs}");
        for row in api_rows(&v) {
            texts.insert(row.2.clone());
            texts.insert(row.4.trim().to_string());
        }
    }
    assert!(texts.len() > 10);

    // One call on each other surface, with a snapshot token in the args.
    let (st, b) = post(
        &s.addr,
        "/v1/tools/search_code",
        &[("Authorization", &auth)],
        json!({"query": "healthHandler", "refs": ["refs/**"]})
            .to_string()
            .as_bytes(),
    );
    assert_eq!(st, 200);
    let env: Value = serde_json::from_slice(&b).unwrap();
    let snap = env["snapshot"].as_str().unwrap().to_string();
    let generation = env["generation"].as_str().unwrap().to_string();
    // Argument paths are the caller's own input, and are logged.
    asked.push_str("README.md\nhealthHandler\n");
    let mcp = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
        "params": {"name": "read_file", "arguments":
            {"repo": "fixtures/alpha", "path": "README.md", "snapshot": snap}}});
    let (st, _) = post(
        &s.addr,
        "/mcp",
        &[
            ("Authorization", &auth),
            ("Accept", "application/json, text/event-stream"),
            ("MCP-Protocol-Version", "2025-06-18"),
        ],
        mcp.to_string().as_bytes(),
    );
    assert_eq!(st, 200);
    let bob = bearer(BOB);
    let (st, _) = post(
        &s.addr,
        "/api/search",
        &[("Authorization", &bob)],
        br#"{"Q": "select:file e"}"#,
    );
    assert_eq!(st, 400);
    drop(s);

    let text = std::fs::read_to_string(&log).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // 401s are never logged (no principal).
    assert_eq!(lines.len(), n_calls + 3, "{text}");
    for tok in [ALICE, BOB, snap.as_str(), generation.as_str(), &key_hex] {
        assert!(!text.contains(tok), "the log holds {tok:?}");
    }
    // Result text that is not the caller's own query string.
    for t in texts
        .iter()
        .filter(|t| t.len() >= 8 && !asked.contains(t.as_str()))
    {
        assert!(
            !text.contains(t.as_str()),
            "the log holds result text {t:?}"
        );
    }
    assert!(!text.contains("example.test"));
    let k: [u8; 32] = [0x5a; 32];
    let hash = |id: &str| -> String {
        blake3::keyed_hash(&k, id.as_bytes()).as_bytes()[..16]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let transports: BTreeSet<&str> = lines
        .iter()
        .map(|l| l["transport"].as_str().unwrap())
        .collect();
    assert_eq!(transports, BTreeSet::from(["api_search", "http", "mcp"]));
    for l in &lines {
        assert_eq!(l["elapsed_note"], "non-gating");
        assert!(l["ts"].as_str().unwrap().ends_with('Z'));
        let who = if l["error"] == "invalid_query" {
            "bob"
        } else {
            "alice"
        };
        assert_eq!(l["principal"], json!(hash(who)), "{l}");
    }
    let api_line = &lines[0];
    assert_eq!(api_line["tool"], "search");
    assert_eq!(api_line["class"], "batch");
    assert_eq!(api_line["complete"], json!(true));
    assert!(api_line["rows"].as_u64().is_some());
    let mcp_line = lines.iter().find(|l| l["transport"] == "mcp").unwrap();
    assert_eq!(mcp_line["tool"], "read_file");
    assert_eq!(mcp_line["args"]["snapshot"], json!(true));
    assert_eq!(mcp_line["args"]["path"], "README.md");
    let http_line = lines.iter().find(|l| l["transport"] == "http").unwrap();
    assert_eq!(http_line["args"]["query"], "healthHandler");
    assert_eq!(http_line["class"], "interactive");
    assert_eq!(http_line["complete"], json!(true));
}

#[test]
fn serve_refuses_bad_log_files_and_parity_off_loopback() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let key = dir.path().join("k");
    write_private(&key, &[1u8; 32]);
    let log = dir.path().join("q.log");
    let run = |extra: &[&str]| {
        let out = serve_cmd(dir.path(), extra).output().unwrap();
        assert!(!out.status.success(), "{extra:?} started");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    let k = key.to_str().unwrap();
    let l = log.to_str().unwrap();
    // A readable key.
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o640)).unwrap();
    let e = run(&[
        "--listen",
        "127.0.0.1:0",
        "--query-log",
        l,
        "--query-log-key",
        k,
    ]);
    assert!(e.contains("chmod 600"), "{e}");
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    // A readable existing log.
    std::fs::write(&log, b"").unwrap();
    std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
    let e = run(&[
        "--listen",
        "127.0.0.1:0",
        "--query-log",
        l,
        "--query-log-key",
        k,
    ]);
    assert!(e.contains("chmod 600"), "{e}");
    // A key of the wrong size.
    write_private(&key, b"0123");
    let e = run(&[
        "--listen",
        "127.0.0.1:0",
        "--query-log",
        l,
        "--query-log-key",
        k,
    ]);
    assert!(e.contains("32 raw bytes"), "{e}");
    // One flag without the other.
    run(&["--listen", "127.0.0.1:0", "--query-log", l]);
    // Parity budgets off loopback.
    let e = run(&[
        "--listen",
        "0.0.0.0:0",
        "--allow-dev-tokens-on-network",
        "--budget-profile",
        "parity",
    ]);
    assert!(e.contains("loopback"), "{e}");
    let e = run(&["--listen", "127.0.0.1:0", "--budget-profile", "huge"]);
    assert!(e.contains("budget-profile"), "{e}");
}

#[test]
fn principal_hash_is_keyed_and_stable() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let clock: Arc<dyn Clock> = Arc::new(ManualClock::fixed());
    let open = |name: &str, key: &[u8]| {
        let k = dir.path().join(format!("{name}.key"));
        write_private(&k, key);
        QueryLog::open(
            &dir.path().join(format!("{name}.log")),
            &k,
            1 << 20,
            clock.clone(),
        )
        .unwrap()
    };
    let a = open("a", &[1u8; 32]);
    let a2 = open("a2", &[1u8; 32]);
    let b = open("b", &[2u8; 32]);
    let bob = Principal::user("bob@example.test");
    assert_eq!(a.principal_hash(&bob), a2.principal_hash(&bob));
    assert_ne!(a.principal_hash(&bob), b.principal_hash(&bob));
    assert_ne!(
        a.principal_hash(&bob),
        a.principal_hash(&Principal::user("alice"))
    );
    assert_eq!(a.principal_hash(&bob).len(), 32);
    // A plain (unkeyed) hash is not what is logged.
    let plain = blake3::hash(b"bob@example.test").to_hex();
    assert!(!plain.starts_with(&a.principal_hash(&bob)));
}

#[test]
fn a_full_log_says_so_once_and_stops() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let k = dir.path().join("k");
    write_private(&k, &[3u8; 32]);
    let path = dir.path().join("q.log");
    let log = QueryLog::open(&path, &k, 600, Arc::new(ManualClock::fixed())).unwrap();
    let p = Principal::user("alice");
    let args = json!({"query": "x".repeat(100)});
    for _ in 0..10 {
        log.record(&Entry {
            principal: &p,
            transport: "http",
            tool: "search_code",
            class: "interactive",
            args: &args,
            outcome: &LogOutcome::default(),
            elapsed: Duration::from_millis(3),
        });
    }
    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert!(lines.len() >= 2, "{text}");
    assert_eq!(
        lines.iter().filter(|l| l.contains("log_full")).count(),
        1,
        "{text}"
    );
    assert!(lines.last().unwrap().contains("log_full"));
    assert!(text.len() <= 600 + 64);
    assert_eq!(log.dropped(), 0);
    // Reopening appends (and counts what is there).
    let again = QueryLog::open(&path, &k, 600, Arc::new(ManualClock::fixed())).unwrap();
    again.record(&Entry {
        principal: &p,
        transport: "http",
        tool: "search_code",
        class: "interactive",
        args: &args,
        outcome: &LogOutcome::default(),
        elapsed: Duration::ZERO,
    });
    let after = std::fs::read_to_string(&path).unwrap();
    assert!(after.starts_with(&text));
    assert_eq!(after.lines().count(), lines.len() + 1);
    assert!(after.lines().last().unwrap().contains("log_full"));
    let _ = fixture().manifest.repos.len();
}

/// A GET with a bearer token, like [`post`].
fn get(addr: &str, path: &str, auth: &str) -> (u16, Vec<u8>) {
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
    let head = format!(
        "GET {path} HTTP/1.0\r\nHost: {addr}\r\nAuthorization: {auth}\r\nConnection: close\r\n\r\n"
    );
    s.write_all(head.as_bytes()).unwrap();
    let mut raw = Vec::new();
    s.read_to_end(&mut raw).unwrap();
    let r = lanternfish_harness::http::parse_response(&raw).unwrap();
    (r.status, r.body)
}

/// D81 (R45): `--budget-profile eval` fails closed on a listener that is
/// not loopback. The binary has one listener, `--listen` (HTTP; `/mcp`,
/// `/v1/tools`, `/api/search` and `--ui` are routes on it; there is no
/// metrics or other listener): an IPv4 or IPv6 wildcard, a routable
/// address and an IPv4-mapped loopback are each refused with the fixed
/// error, before anything is bound, with or without
/// `--allow-dev-tokens-on-network` or `--ui`. A host name is refused by
/// the argument parser (`--listen` is a socket address, never resolved).
/// An alt backend refuses any non-default profile.
#[test]
fn d81_eval_refuses_every_non_loopback_listener() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let run = |extra: &[&str]| {
        let out = serve_cmd(dir.path(), extra).output().unwrap();
        assert!(!out.status.success(), "{extra:?} started");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(!stdout.contains("listening on"), "{extra:?}: {stdout}");
        String::from_utf8_lossy(&out.stderr).into_owned()
    };
    for listen in [
        "0.0.0.0:0",
        "[::]:0",
        "192.0.2.1:8765",
        "[::ffff:127.0.0.1]:0",
    ] {
        for extra in [
            &[][..],
            &["--allow-dev-tokens-on-network"][..],
            &["--ui"][..],
        ] {
            let mut args = vec!["--listen", listen, "--budget-profile", "eval"];
            args.extend_from_slice(extra);
            let e = run(&args);
            assert!(
                e.contains(
                    "--budget-profile eval needs a loopback --listen (127.0.0.0/8 or ::1); \
                     nothing was served"
                ),
                "{args:?}: {e}"
            );
        }
    }
    let e = run(&["--listen", "localhost:0", "--budget-profile", "eval"]);
    assert!(e.contains("--listen"), "{e}");
    let e = run(&[
        "--listen",
        "127.0.0.1:0",
        "--budget-profile",
        "eval",
        "--backend",
        "rg",
        "--arm",
        "search",
        "--checkouts",
        dir.path().to_str().unwrap(),
    ]);
    assert!(e.contains("--budget-profile eval is refused"), "{e}");
    let e = run(&["--listen", "127.0.0.1:0", "--budget-profile", "evals"]);
    assert!(e.contains("(default, parity, eval)"), "{e}");
}

/// D81 (R45): on loopback, `eval` serves and names itself on every tool
/// answer a pool records (`search_code` and `read_file`, over
/// `/v1/tools` and `/mcp`) and in `/v1/identity`'s `backend_config`; the
/// default profile's answers and identity carry no such key.
#[test]
fn d81_served_eval_names_the_profile_and_default_does_not() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let auth = bearer(ALICE);
    for (profile, want) in [("default", None), ("eval", Some("eval"))] {
        let s = spawn(
            dir.path(),
            &["--listen", "127.0.0.1:0", "--budget-profile", profile],
        );
        let (st, b) = post(
            &s.addr,
            "/v1/tools/search_code",
            &[("Authorization", &auth)],
            json!({"query": "healthHandler", "refs": ["refs/**"]})
                .to_string()
                .as_bytes(),
        );
        assert_eq!(st, 200);
        let env: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(env.get("budget_profile").and_then(Value::as_str), want);
        let snap = env["snapshot"].as_str().unwrap().to_string();
        let (st, b) = post(
            &s.addr,
            "/v1/tools/read_file",
            &[("Authorization", &auth)],
            json!({"repo": "fixtures/alpha", "path": "README.md", "snapshot": snap})
                .to_string()
                .as_bytes(),
        );
        assert_eq!(st, 200);
        let rf: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(rf.get("budget_profile").and_then(Value::as_str), want);
        let mcp = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
            "params": {"name": "read_file", "arguments":
                {"repo": "fixtures/alpha", "path": "README.md", "snapshot": snap}}});
        let (st, b) = post(
            &s.addr,
            "/mcp",
            &[
                ("Authorization", &auth),
                ("Accept", "application/json, text/event-stream"),
                ("MCP-Protocol-Version", "2025-06-18"),
            ],
            mcp.to_string().as_bytes(),
        );
        assert_eq!(st, 200);
        let text = String::from_utf8_lossy(&b);
        assert!(text.contains("README"), "{text}");
        assert_eq!(
            text.contains(r#""budget_profile":"eval""#)
                || text.contains(r#"\"budget_profile\":\"eval\""#),
            want.is_some(),
            "{text}"
        );
        assert_eq!(text.contains("budget_profile"), want.is_some(), "{text}");
        let (st, b) = get(&s.addr, "/v1/identity", &auth);
        assert_eq!(st, 200);
        let id: Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(
            id["backend_config"]
                .get("budget_profile")
                .and_then(Value::as_str),
            want,
            "{id}"
        );
    }
}

/// R107 (review M2): a requested k stop whose query also matches edge's
/// file at a non-UTF-8 path, with edge's rows in the answer: the 422 with
/// exactly the one entry in error mode; in disclose mode the k-stopped
/// 200 with `complete: false`, the entry, and the canonical first rows.
#[test]
fn a_k_stop_with_a_non_utf8_hit_is_the_422_or_disclosed() {
    let core = core(Budgets::default());
    let s = "case:no content:\"e\"";
    let (r, v) = api(
        &core,
        "alice",
        &json!({"Q": s, "Opts": {"MaxDocDisplayCount": 2}}),
    );
    assert_eq!(r.status, 422, "{v}");
    assert_eq!(
        v["Lanternfish"]["skipped"].as_array().unwrap().len(),
        1,
        "{v}"
    );
    assert_eq!(
        non_utf8::entries(&v["Lanternfish"]["skipped"]),
        non_utf8::want(true)
    );
    let (r, v) = api(
        &core,
        "alice",
        &json!({"Q": s, "Opts": {"MaxDocDisplayCount": 2, "Lanternfish": {"Partial": "disclose"}}}),
    );
    assert_eq!(r.status, 200, "{v}");
    assert_eq!(v["Lanternfish"]["complete"], json!(false), "{v}");
    assert_eq!(v["Lanternfish"]["truncation"], "k_limit", "{v}");
    assert_eq!(
        non_utf8::entries(&v["Lanternfish"]["skipped"]),
        non_utf8::want(true)
    );
    assert_eq!(v["Result"]["Files"].as_array().unwrap().len(), 2, "{v}");
    assert_eq!(v["Result"]["FileCount"], json!(3), "{v}");
    let (want, _) = search_rows(&core, "alice", s, json!(2));
    assert_eq!(cut(&api_rows(&v)), want);
    // Edge's rows are in the unrestricted answer this k stop is cut from.
    let (all, _) = search_rows(&core, "alice", s, Value::Null);
    assert!(
        all.iter().any(|r| r.0 == non_utf8::REPO),
        "edge rows exercised"
    );
}

/// R107: the fixture's `bad-\xff.txt` (non-UTF-8 path, content never
/// indexed) matches `NON_UTF8_PATH_MARKER`. `/api/search` never returns a
/// short list: the answer is the 422 naming `non_utf8_path`, not a 200
/// with no files.
#[test]
fn a_matching_non_utf8_path_is_a_422_never_an_empty_200() {
    let core = core(Budgets::default());
    for q in [
        "NON_UTF8_PATH_MARKER",
        "r:fixtures/edge NON_UTF8_PATH_MARKER",
    ] {
        let (r, v) = api(&core, "alice", &json!({"Q": q, "Opts": {}}));
        assert_eq!(r.status, 422, "{q}: {v}");
        let skipped = v["Lanternfish"]["skipped"].as_array().unwrap();
        assert!(
            skipped.iter().any(|s| s["reason"] == "non_utf8_path"
                && s["scope"]["repo"] == "fixtures/edge"
                && s["count"] == 1),
            "{q}: {v}"
        );
    }
}

/// R121 HIGH 2: `/api/search` searches `refs/**`, a ref glob. A visible
/// repo whose code host advertised refs lanternfish cannot name makes a
/// no-match answer short: those refs were never searched, so zero files
/// is not zoekt's "definitely nothing". Error mode answers the 422; disclose
/// mode a 200 with `complete: false` and the repo in `ShardsSkipped`. An
/// answer with files keeps `refs_unnameable` informational, and an entry
/// for a repo that is not visible (here: not in the index at all) is never
/// told: byte for byte the answer without it.
#[test]
fn unnameable_refs_make_a_no_match_answer_short() {
    let unnameable = |repo: &str| PendingView {
        unnameable_refs: [(repo.to_string(), 3)].into_iter().collect(),
        ..PendingView::default()
    };
    let core = pending_core(Budgets::default(), unnameable("fixtures/alpha"));
    let miss = json!({"Q": "case:yes content:\"NoSuchThingAnywhere\"", "Opts": {}});
    let disclose = pol(PartialMode::Disclose, true);
    let mut wrong = Vec::new();
    // Error mode: never a clean 200 with no files.
    let (r, v) = api_with(&core, &miss, None, &ApiSearchPolicy::default());
    if r.status != 422 {
        wrong.push(format!("error mode: {} {v}", r.status));
    } else {
        assert_eq!(v["Lanternfish"]["complete"], json!(false), "{v}");
        assert!(
            v["Error"].as_str().unwrap().contains("refs_unnameable"),
            "{v}"
        );
        assert_eq!(r.outcome.truncation.as_deref(), Some("refs_unnameable"));
    }
    // Disclose mode: a 200 that says it is short.
    let (r, v) = api_with(&core, &miss, None, &disclose);
    assert_eq!(r.status, 200, "{v}");
    if v["Lanternfish"]["complete"] != json!(false) {
        wrong.push(format!("disclose mode: {v}"));
    } else {
        assert_eq!(v["Result"]["ShardsSkipped"], json!(1), "{v}");
        assert_eq!(
            skips(&v),
            vec![(
                "refs_unnameable".to_string(),
                Some("fixtures/alpha".to_string())
            )]
        );
        assert_eq!(r.outcome.complete, Some(false));
        assert_eq!(r.outcome.truncation.as_deref(), Some("refs_unnameable"));
    }
    assert!(
        wrong.is_empty(),
        "no-match answers over unnameable refs read as definite:\n{}",
        wrong.join("\n")
    );
    // An answer with files: informational, complete in both modes.
    let (r, v) = api_with(&core, &health(), None, &ApiSearchPolicy::default());
    assert_eq!(r.status, 200, "{v}");
    assert!(v.get("Lanternfish").is_none(), "{v}");
    let (r, v) = api_with(&core, &with_partial(&health(), "disclose"), None, &disclose);
    assert_eq!(r.status, 200, "{v}");
    assert_eq!(v["Lanternfish"]["complete"], json!(true), "{v}");
    assert_eq!(v["Result"]["ShardsSkipped"], json!(0), "{v}");
    // Hidden equals absent: an entry for a repo no one can see changes
    // nothing, in either mode.
    let ghost = pending_core(Budgets::default(), unnameable("fixtures/ghost"));
    let plain = pending_core(Budgets::default(), PendingView::default());
    for p in [&ApiSearchPolicy::default(), &disclose] {
        let (a, va) = api_with(&ghost, &miss, None, p);
        let (b, _) = api_with(&plain, &miss, None, p);
        assert_eq!(a.status, 200, "{va}");
        assert_eq!(a.body, b.body);
    }
}

/// A reply past the bytes one answer may hold is the `budget` 422: the
/// files, their lines (repeated at every place) and their context.
#[test]
fn a_reply_that_is_too_large_is_the_budget_422() {
    let q = "case:no content:\"e\" -repo:^fixtures/edge$";
    let run = |held_bytes: usize, n: usize| {
        let core = core(Budgets {
            held_bytes,
            ..Budgets::default()
        });
        let opts = json!({"NumContextLines": n});
        let (r, v) = api(&core, "alice", &json!({"Q": q, "Opts": opts}));
        if r.status != 200 {
            assert_eq!(r.status, 422, "{v}");
            assert_eq!(v["Lanternfish"]["truncation"], "budget", "{v}");
            assert!(v.get("Result").is_none(), "{v}");
            assert!(v.to_string().contains("one answer can hold"), "{v}");
        }
        (r.status, r.body.len())
    };
    let (status, plain) = run(usize::MAX, 0);
    assert_eq!(status, 200);
    let (status, wide) = run(usize::MAX, 5);
    assert_eq!(status, 200);
    assert!(wide > 2 * plain, "{plain} {wide}");
    // Room for the reply, not for its context.
    assert_eq!(run(2 * plain, 0).0, 200);
    assert_eq!(run(2 * plain, 5).0, 422);
}

/// Context that ends in a last line without a newline has one all the same,
/// as `Line` has.
#[test]
fn context_at_the_end_of_a_file_without_a_newline() {
    let dir = tempfile::tempdir().unwrap();
    let files = vec![("f.txt", "first\nneedle\nlast".to_string())];
    let m = corpus::make_corpus(
        dir.path(),
        "t",
        vec![("h/r", "main", vec![("main", files)])],
    );
    let snap = corpus::build_index(&m, &dir.path().join("idx"));
    let clock = Arc::new(ManualClock::fixed());
    let core = Core::new(
        Arc::new(StaticSource::new(snap)),
        Arc::new(AllVisible::new(clock.now())),
        clock,
    );
    let body = json!({"Q": "needle", "Opts": {"NumContextLines": 3}});
    let (_, v) = api(&core, "a", &body);
    let line = &v["Result"]["Files"][0]["LineMatches"][0];
    let of = |k: &str| b64_decode(line[k].as_str().unwrap());
    assert_eq!(of("Before"), b"first\n");
    assert_eq!(of("After"), b"last\n");
}

/// The files fit in memory, where they share their text; the reply, which
/// repeats it for each, does not.
#[test]
fn a_reply_that_repeats_one_file_very_often_is_the_budget_422() {
    let dir = tempfile::tempdir().unwrap();
    let text = "needle in a line of some length\n".repeat(300);
    let files: Vec<(&'static str, String)> = (0..60)
        .map(|i| (&*format!("d{i}/f.txt").leak(), text.clone()))
        .collect();
    let specs = vec![("h/r", "main", vec![("main", files)])];
    let m = corpus::make_corpus(dir.path(), "t", specs);
    let snap = corpus::build_index(&m, &dir.path().join("idx"));
    let run = |held_bytes: usize| {
        let clock = Arc::new(ManualClock::fixed());
        let core = Core::with_config(
            Arc::new(StaticSource::new(snap.clone())),
            Arc::new(AllVisible::new(clock.now())),
            clock,
            CoreConfig {
                budgets: Budgets {
                    held_bytes,
                    ..Budgets::default()
                },
                ..Default::default()
            },
        );
        let search = core.begin(&Principal::user("a"), None).unwrap();
        let scope = search.scope_where(None, None, &|_| true).unwrap();
        let args = serde_json::from_value(json!({"query": "needle"})).unwrap();
        let program = lanternfish_server::search_code::compile(&args)
            .unwrap()
            .program;
        let opts = lanternfish_server::core::RunOpts::new(None);
        let whole = search.run(&program, &scope, &opts).unwrap().complete;
        (
            whole,
            api(&core, "a", &json!({"Q": "needle", "Opts": {}}))
                .0
                .status,
        )
    };
    assert_eq!(run(256 << 20), (true, 200));
    assert_eq!(run(200_000), (true, 422));
}
