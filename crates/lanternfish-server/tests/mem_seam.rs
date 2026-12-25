//! The core over an in-memory [`IndexSnapshot`]: proves the seam is
//! implementable outside the spike adapter (what the catalog work will do),
//! and pins the §5.3 ordering rule on a corpus where **doc-id order differs
//! from canonical order** because a private ref saw a blob first. The
//! fixture index assigns doc ids in canonical first-seen order, so it cannot
//! catch a doc-order top-k; this corpus can.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use anyhow::{Result, bail};
use lanternfish_core::{BlobKey, HashAlgo, Query, QueryClass};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, Ctx, SearchOutcome};
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{
    DocId, IndexSnapshot, LineMatcher, Occ, OccExpander, Plan, RefInfo, RepoInfo, StaticSource,
};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility, Visibility};
use roaring::RoaringBitmap;

#[derive(Debug)]
struct MemSnap {
    repos: Vec<RepoInfo>,
    refs: Vec<RefInfo>,
    paths: Vec<String>,
    docs: Vec<Vec<u8>>,
    occs: Vec<Vec<Occ>>,
    ref_rank: Vec<u32>,
}

/// `(repo, ref, path, content)` rows; doc ids follow first appearance of a
/// content in row order (not canonical order).
fn mem(rows: &[(&str, &str, &str, &str)]) -> MemSnap {
    mem_with_default(rows, "refs/heads/main")
}

/// As [`mem`], with every repo's default branch named `default`.
fn mem_with_default(rows: &[(&str, &str, &str, &str)], default: &str) -> MemSnap {
    let mut repo_ids: Vec<&str> = rows.iter().map(|r| r.0).collect();
    repo_ids.sort();
    repo_ids.dedup();
    let mut refs_sorted: Vec<(&str, &str)> = rows.iter().map(|r| (r.0, r.1)).collect();
    refs_sorted.sort();
    refs_sorted.dedup();
    let mut paths: Vec<String> = rows.iter().map(|r| r.2.to_string()).collect();
    paths.sort();
    paths.dedup();
    // Ref ids in row order of first appearance (deliberately not sorted).
    let mut ref_ids: Vec<(&str, &str)> = Vec::new();
    for r in rows {
        if !ref_ids.contains(&(r.0, r.1)) {
            ref_ids.push((r.0, r.1));
        }
    }
    let refs: Vec<RefInfo> = ref_ids
        .iter()
        .map(|(repo, name)| {
            // Commits depend on the ref's identity, not its id.
            let h = blake3::hash(format!("{repo}@{name}").as_bytes()).to_hex();
            RefInfo {
                repo: repo_ids.iter().position(|x| x == repo).unwrap() as u32,
                name: name.to_string(),
                commit: h[..40].to_string(),
                root_tree: h[24..64].to_string(),
            }
        })
        .collect();
    let repos: Vec<RepoInfo> = repo_ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let mut mine: Vec<u32> = (0..refs.len() as u32)
                .filter(|&r| refs[r as usize].repo == i as u32)
                .collect();
            mine.sort_by(|a, b| refs[*a as usize].name.cmp(&refs[*b as usize].name));
            RepoInfo {
                id: id.to_string(),
                default_ref: mine
                    .iter()
                    .copied()
                    .find(|&r| refs[r as usize].name == default),
                algo: HashAlgo::Sha1,
                mirror: "/nonexistent".into(),
                refs: mine,
            }
        })
        .collect();
    let ref_rank: Vec<u32> = ref_ids
        .iter()
        .map(|k| refs_sorted.iter().position(|x| x == k).unwrap() as u32)
        .collect();
    let mut docs: Vec<Vec<u8>> = Vec::new();
    let mut occs: Vec<Vec<Occ>> = Vec::new();
    let mut by_content: HashMap<&str, usize> = HashMap::new();
    for r in rows {
        let d = *by_content.entry(r.3).or_insert_with(|| {
            docs.push(r.3.as_bytes().to_vec());
            occs.push(Vec::new());
            docs.len() - 1
        });
        occs[d].push(Occ {
            ref_id: ref_ids.iter().position(|x| *x == (r.0, r.1)).unwrap() as u32,
            path_id: paths.iter().position(|p| p == r.2).unwrap() as u32,
        });
    }
    MemSnap {
        repos,
        refs,
        paths,
        docs,
        occs,
        ref_rank,
    }
}

#[derive(Debug)]
struct RxMatcher(regex::bytes::Regex);

impl LineMatcher for RxMatcher {
    fn matching_lines(&self, content: &[u8], out: &mut Vec<(u64, Range<usize>)>) {
        let mut start = 0;
        for (i, line) in content.split(|b| *b == b'\n').enumerate() {
            if self.0.is_match(line) {
                out.push((i as u64 + 1, start..start + line.len()));
            }
            start += line.len() + 1;
        }
    }
}

struct MemExpander<'a>(&'a MemSnap);

impl OccExpander for MemExpander<'_> {
    fn occurrences(&mut self, doc: DocId, out: &mut Vec<Occ>) -> Result<()> {
        out.extend(self.0.occs[doc as usize].iter().copied());
        Ok(())
    }
}

impl IndexSnapshot for MemSnap {
    fn internal_generation(&self) -> u64 {
        1
    }
    fn content_rules(&self) -> &lanternfish_core::SkipRules {
        &lanternfish_core::SkipRules::LEGACY_D2
    }
    fn repos(&self) -> &[RepoInfo] {
        &self.repos
    }
    fn refs(&self) -> &[RefInfo] {
        &self.refs
    }
    fn repo_by_id(&self, id: &str) -> Option<u32> {
        self.repos.iter().position(|r| r.id == id).map(|i| i as u32)
    }
    fn ref_by_name(&self, repo: u32, full: &str) -> Option<u32> {
        self.refs
            .iter()
            .position(|r| r.repo == repo && r.name == full)
            .map(|i| i as u32)
    }
    fn plan(&self, q: &Query) -> Result<Plan> {
        Ok(Plan {
            cands: None,
            matcher: Box::new(RxMatcher(regex::bytes::Regex::new(&q.effective_regex())?)),
            grams: 0,
            full_scan: true,
        })
    }
    fn docs_of_refs(&self, refs: &RoaringBitmap) -> Result<Arc<RoaringBitmap>> {
        Ok(Arc::new(
            (0..self.docs.len() as u32)
                .filter(|&d| {
                    self.occs[d as usize]
                        .iter()
                        .any(|o| refs.contains(o.ref_id))
                })
                .collect(),
        ))
    }
    fn content(&self, doc: DocId) -> Result<&[u8]> {
        Ok(&self.docs[doc as usize])
    }
    fn expander(&self) -> Result<Box<dyn OccExpander + '_>> {
        Ok(Box::new(MemExpander(self)))
    }
    fn path(&self, path_id: u32) -> Result<&str> {
        Ok(&self.paths[path_id as usize])
    }
    fn group_order_key(&self, occ: Occ) -> Result<(u32, u32)> {
        Ok((self.ref_rank[occ.ref_id as usize], occ.path_id))
    }
    fn blob_key(&self, doc: DocId) -> Result<BlobKey> {
        Ok(BlobKey::sha1(&format!("{:040x}", doc + 1))?)
    }
    fn doc_of_blob(&self, _key: &BlobKey) -> Option<DocId> {
        None
    }
    fn lookup(&self, _ref_id: u32, _path: &str) -> Result<Option<DocId>> {
        bail!("not used")
    }
}

/// Doc ids: the private fork sees the "late" blob first, so doc 0 is a blob
/// whose only *public* occurrence sorts last, and the blob that sorts first
/// publicly has the highest doc id.
const FULL: &[(&str, &str, &str, &str)] = &[
    ("priv/fork", "refs/heads/main", "a.txt", "NEEDLE zeta"),
    ("pub/b", "refs/heads/main", "b.txt", "NEEDLE beta"),
    ("pub/c", "refs/heads/main", "c.txt", "NEEDLE gamma"),
    ("pub/z", "refs/heads/main", "z.txt", "NEEDLE zeta"),
    ("pub/y", "refs/heads/main", "y.txt", "NEEDLE ypsilon"),
    ("priv/fork", "refs/heads/main", "q.txt", "NEEDLE alpha"),
    ("pub/a", "refs/heads/main", "a.txt", "NEEDLE alpha"),
    ("pub/a", "refs/heads/dev", "a.txt", "NEEDLE alpha"),
    (
        "pub/a",
        "refs/heads/main",
        "secret.txt",
        "NEEDLE private-only",
    ),
];

fn public(
    rows: &[(&'static str, &'static str, &'static str, &'static str)],
) -> Vec<(&'static str, &'static str, &'static str, &'static str)> {
    rows.iter()
        .copied()
        .filter(|r| r.0.starts_with("pub/") && r.2 != "secret.txt")
        .collect()
}

fn needle() -> Query {
    Query {
        id: "n".into(),
        class: QueryClass::C1,
        pattern: "NEEDLE".into(),
        is_regex: false,
        case_sensitive: true,
        filters: Default::default(),
        k: None,
    }
}

fn render(ctx: &Ctx, o: &SearchOutcome) -> Vec<String> {
    let mut v: Vec<String> = o
        .groups
        .iter()
        .map(|g| {
            let (r, n) = ctx.ref_name(&g.rf);
            format!("{r}@{n}:{} {:?}", g.path, g.lines)
        })
        .collect();
    v.push(format!("complete={} {:?}", o.complete, o.truncation));
    v
}

/// The in-memory corpus has no mirrors and no file at a non-UTF-8 path:
/// every tree lists empty (a path-less `search_code` lists the scope's
/// trees to check such files, R107).
#[derive(Debug)]
struct NoTrees;

impl lanternfish_server::trees::TreeSource for NoTrees {
    fn list(
        &self,
        _repo: &RepoInfo,
        _tree: &str,
        _rules: &lanternfish_core::SkipRules,
        _indexed: &dyn Fn(&str) -> bool,
    ) -> Result<Arc<lanternfish_server::trees::TreeListing>> {
        Ok(Arc::default())
    }

    fn read_blob(&self, _repo: &RepoInfo, _oid: &str) -> Result<Option<Vec<u8>>> {
        bail!("no mirrors")
    }

    fn contains(
        &self,
        _repo: &RepoInfo,
        _commit: &str,
        _tips: &[&str],
        _cancel: &lanternfish_server::admission::CancelToken,
    ) -> Result<Vec<Option<bool>>> {
        bail!("no mirrors")
    }
}

fn core(snap: MemSnap, vis: Arc<dyn Visibility>, c: Arc<ManualClock>) -> Core {
    Core::with_config(
        Arc::new(StaticSource::new(Arc::new(snap))),
        vis,
        c,
        lanternfish_server::core::CoreConfig {
            trees: Some(Arc::new(NoTrees)),
            ..Default::default()
        },
    )
}

#[test]
fn doc_order_differs_from_canonical_order() {
    let s = mem(FULL);
    // Precondition: doc 0's earliest occurrence is private, and its first
    // public occurrence sorts after every other public group.
    assert_eq!(s.docs[0], b"NEEDLE zeta");
    let c = Arc::new(ManualClock::fixed());
    let vis: Arc<dyn Visibility> = Arc::new(
        RefSetVisibility::from_rules(
            [
                ("bob", &["pub/*", "!pub/a@refs/heads/main"][..]),
                ("eve", &["pub/*"][..]),
            ],
            c.now(),
        )
        .unwrap(),
    );
    let a = core(mem(FULL), vis, c.clone());
    for who in ["bob", "eve"] {
        let ctx = a.begin(&Principal::user(who), None).unwrap();
        let scope = ctx.all_refs_scope(None);
        let all = ctx.search(&needle(), &scope, None).unwrap();
        assert!(all.complete);
        for k in 1..=all.groups.len() + 1 {
            let top = ctx.search(&needle(), &scope, Some(k)).unwrap();
            let n = k.min(all.groups.len());
            assert_eq!(top.groups[..], all.groups[..n], "{who} k={k}");
            assert_eq!(top.complete, all.groups.len() <= k, "{who} k={k}");
        }
    }
}

#[test]
fn restricted_oracle_over_a_reordered_corpus() {
    let c = Arc::new(ManualClock::fixed());
    let vis: Arc<dyn Visibility> = Arc::new(
        RefSetVisibility::from_rules([("pub", &["pub/*", "!pub/a@refs/heads/main"][..])], c.now())
            .unwrap(),
    );
    let a = core(mem(FULL), vis, c.clone());
    // R: only the visible rows, in their own first-seen order.
    let rows: Vec<_> = public(FULL)
        .into_iter()
        .filter(|r| !(r.0 == "pub/a" && r.1 == "refs/heads/main"))
        .collect();
    let r = core(mem(&rows), Arc::new(AllVisible::new(c.now())), c.clone());
    let ca = a.begin(&Principal::user("pub"), None).unwrap();
    let cr = r.begin(&Principal::user("x"), None).unwrap();
    assert_eq!(ca.generation(), cr.generation());
    for k in [None, Some(1), Some(2), Some(3), Some(4), Some(9)] {
        for (sa, sr) in [
            (ca.all_refs_scope(None), cr.all_refs_scope(None)),
            (ca.default_scope(None), cr.default_scope(None)),
        ] {
            let oa = ca.search(&needle(), &sa, k).unwrap();
            let or = cr.search(&needle(), &sr, k).unwrap();
            assert_eq!(render(&ca, &oa), render(&cr, &or), "k={k:?}");
            assert_eq!(
                serde_json::to_string(&oa.skipped).unwrap(),
                serde_json::to_string(&or.skipped).unwrap()
            );
        }
    }
}

#[test]
fn generation_tracks_the_visible_default_branch() {
    // Same visible refs and commits; only the default branch differs.
    let rows = &[
        ("pub/a", "refs/heads/main", "a.txt", "NEEDLE one"),
        ("pub/a", "refs/heads/dev", "a.txt", "NEEDLE two"),
    ];
    let c = Arc::new(ManualClock::fixed());
    let gen_of = |snap: MemSnap, who: &str, rules: &[&str]| {
        let vis: Arc<dyn Visibility> =
            Arc::new(RefSetVisibility::from_rules([(who, rules)], c.now()).unwrap());
        let core = core(snap, vis, c.clone());
        core.begin(&Principal::user(who), None)
            .unwrap()
            .generation()
            .to_string()
    };
    let all = &["pub/*"][..];
    let main = gen_of(mem_with_default(rows, "refs/heads/main"), "p", all);
    let dev = gen_of(mem_with_default(rows, "refs/heads/dev"), "p", all);
    let none = gen_of(mem_with_default(rows, "refs/heads/gone"), "p", all);
    assert_ne!(main, dev);
    assert_ne!(main, none);
    assert_ne!(dev, none);
    // A principal who cannot see either default gets the same generation
    // whichever is the default.
    let only_dev_main_default = gen_of(
        mem_with_default(rows, "refs/heads/main"),
        "q",
        &["pub/a@refs/heads/dev"],
    );
    let only_dev_gone_default = gen_of(
        mem_with_default(rows, "refs/heads/gone"),
        "q",
        &["pub/a@refs/heads/dev"],
    );
    assert_eq!(only_dev_main_default, only_dev_gone_default);
}

#[test]
fn scopes_are_bound_to_their_ctx() {
    let c = Arc::new(ManualClock::fixed());
    let a = core(mem(FULL), Arc::new(AllVisible::new(c.now())), c.clone());
    let ctx1 = a.begin(&Principal::user("x"), None).unwrap();
    let ctx2 = a.begin(&Principal::user("x"), None).unwrap();
    let scope = ctx1.all_refs_scope(None);
    assert!(ctx1.search(&needle(), &scope, None).is_ok());
    let e = ctx2.search(&needle(), &scope, None).unwrap_err();
    assert_eq!(e.code.as_str(), "internal");
}

/// Budget cuts land in canonical order, so on a corpus whose doc ids put a
/// privately-first blob at doc 0 the cut (groups, `skipped[]` counts,
/// `exact`) is identical on A and R for every verification budget, in all
/// three modes and both classes.
#[test]
fn budget_cuts_do_not_depend_on_doc_ids() {
    use lanternfish_server::admission::{Budgets, CancelToken};
    use lanternfish_server::core::CoreConfig;
    use lanternfish_server::search_code::{SearchCodeArgs, search_code};

    let c = Arc::new(ManualClock::fixed());
    let rows: Vec<_> = public(FULL)
        .into_iter()
        .filter(|r| !(r.0 == "pub/a" && r.1 == "refs/heads/main"))
        .collect();
    let mut cut_seen = false;
    for bytes in 0..=80u64 {
        let budgets = Budgets {
            verify_bytes_interactive: bytes,
            verify_bytes_batch: bytes,
            ..Budgets::default()
        };
        let mk = |snap: MemSnap, vis: Arc<dyn Visibility>| {
            Core::with_config(
                Arc::new(StaticSource::new(Arc::new(snap))),
                vis,
                c.clone(),
                CoreConfig {
                    budgets,
                    trees: Some(Arc::new(NoTrees)),
                    ..Default::default()
                },
            )
        };
        let vis: Arc<dyn Visibility> = Arc::new(
            RefSetVisibility::from_rules(
                [("pub", &["pub/*", "!pub/a@refs/heads/main"][..])],
                c.now(),
            )
            .unwrap(),
        );
        let a = mk(mem(FULL), vis);
        let r = mk(mem(&rows), Arc::new(AllVisible::new(c.now())));
        for args in [
            r#"{"query":"NEEDLE","refs":["refs/**"],"k":null}"#,
            r#"{"query":"NEEDLE","refs":["refs/**"],"k":2}"#,
            r#"{"query":"NEEDLE","refs":["refs/**"],"mode":"files","k":null}"#,
            r#"{"query":"NEEDLE","refs":["refs/**"],"mode":"repo_counts"}"#,
            r#"{"query":"NEEDLE (alpha or zeta)","syntax":"zoekt","refs":["refs/**"],"k":null}"#,
        ] {
            let args: SearchCodeArgs = serde_json::from_str(args).unwrap();
            let show = |core: &Core, who: &str| {
                let mut v = serde_json::to_value(
                    search_code(core, &Principal::user(who), &args, CancelToken::new()).unwrap(),
                )
                .unwrap();
                v["snapshot"] = "T".into();
                v
            };
            let (va, vr) = (show(&a, "pub"), show(&r, "x"));
            assert_eq!(va, vr, "budget={bytes} {args:?}");
            cut_seen |= va["truncation_reason"]["kind"] == "budget";
        }
    }
    assert!(cut_seen, "the sweep must exercise budget cuts");
}

/// `spans: true` on an engine whose matchers report no spans (this
/// in-memory one: `LineMatcher::reports_spans` is `false`) is refused for
/// the whole answer, exactly as an alt backend refuses it, whatever the
/// caller's scope: never an answer without spans (lane
/// `list-tree-cursor`). The same calls without `spans` answer.
#[test]
fn spans_are_refused_by_an_engine_that_cannot_report_them() {
    use lanternfish_server::admission::CancelToken;
    use lanternfish_server::tools;
    use serde_json::{Value, json};

    let c = Arc::new(ManualClock::fixed());
    let vis: Arc<dyn Visibility> = Arc::new(
        RefSetVisibility::from_rules(
            [("pub", &["pub/*"][..]), ("nobody", &["nothing/here"][..])],
            c.now(),
        )
        .unwrap(),
    );
    let a = core(mem(FULL), vis, c);
    let call = |who: &str, args: &Value| {
        tools::call(
            &a,
            &Principal::user(who),
            "search_code",
            args,
            CancelToken::new(),
        )
    };
    for who in ["pub", "nobody"] {
        for base in [
            json!({"query": "NEEDLE"}),
            json!({"query": "NEEDLE", "refs": ["refs/**"], "k": null}),
            json!({"query": "NEEDLE", "order": "rank"}),
            json!({"query": "NEEDLE -zeta", "syntax": "zoekt", "lines_per_file": 1}),
            json!({"query": "NEEDLE", "scope": {"repos": ["pub/b"]}}),
        ] {
            if who == "nobody" && base.get("scope").is_some() {
                // A repo nobody sees is `unknown_repo` with or without spans.
                continue;
            }
            let plain = call(who, &base);
            assert!(plain.is_ok(), "{who} {base}: {:?}", plain.err());
            if who == "pub" {
                let rows = &plain.as_ref().unwrap().structured["results"];
                assert!(
                    rows.as_array().is_some_and(|r| !r.is_empty()),
                    "{base}: {rows}"
                );
            }
            let mut x = base.clone();
            x["spans"] = json!(true);
            let e = call(who, &x).expect_err(&format!("{who} {x}"));
            assert_eq!(
                e.to_json(),
                json!({"error": {
                    "code": "invalid_argument",
                    "detail": "spans are not available on this server's search backend",
                    "hint": "drop spans",
                }}),
                "{who} {x}"
            );
        }
    }
}
