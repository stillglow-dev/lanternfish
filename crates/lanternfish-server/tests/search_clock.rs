//! What a search does on its time budget, and off it.
//!
//! - Postings and the links above a file are read before the clock starts:
//!   they are of hidden content too, and must not take a caller's time.
//! - Every walk over places looks at the clock (and so at the cancel) all
//!   the time, also among places that are left out: a file can have very
//!   many of them.
//!
//! Nothing here depends on how fast the machine is: a snapshot notes
//! whether the clock ran when it was read, and the clock runs out at the
//! n-th look at it.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/raw_repo.rs"]
mod raw_repo;

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use lanternfish_core::{BlobKey, HashAlgo, Manifest, Query, RefEntry, RepoEntry, SkipRules};
use lanternfish_server::admission::{Budgets, CancelToken, Class};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig, RunOpts};
use lanternfish_server::principal::Principal;
use lanternfish_server::rank::{LiveStats, ProfileSetting, RankConfig};
use lanternfish_server::search_code::{SearchCodeArgs, compile};
use lanternfish_server::snapshot::{
    DocId, IndexSnapshot, Occ, OccExpander, Places, Plan, RefInfo, RepoInfo, StaticSource,
};
use lanternfish_server::tools;
use lanternfish_server::visibility::AllVisible;
use raw_repo::Repo;
use roaring::RoaringBitmap;
use serde_json::{Value, json};

/// Files that stand at 8,000 places each.
const FILES: usize = 6;
/// Looks at the clock that so many places take at least.
const LOOKS: u64 = 8_000 * FILES as u64 / 4_096;

/// `h0/r` with the files `a1` and `a2` and then the many places, and
/// `h1/r` with one file. Each file holds "needle".
fn index(g: &Repo) -> Arc<dyn IndexSnapshot> {
    let file = |name: &str| (name.to_owned(), g.blob(&format!("needle {name}\n")));
    let mut names: Vec<(String, String)> = (0..FILES).map(|i| file(&format!("f{i}"))).collect();
    let mut tree = g.tree(&names);
    for level in 0..3 {
        let mut list: String = (0..20)
            .map(|i| format!("040000 tree {tree}\td{i:02}\n"))
            .collect();
        if level == 2 {
            for (name, blob) in [file("a1"), file("a2")] {
                list.push_str(&format!("100644 blob {blob}\t{name}\n"));
            }
        }
        tree = g.piped(&["mktree"], list.as_bytes());
    }
    names = vec![file("z")];
    let last = g.tree(&names);
    let repo = |id: &str, root: &str| RepoEntry {
        repo_id: id.into(),
        host: "h".into(),
        clone_url: format!("https://h.invalid/{id}.git"),
        mirror_path: g.git_dir.clone(),
        hash_algo: HashAlgo::Sha1,
        default_branch: "refs/heads/main".into(),
        refs: vec![RefEntry {
            name: "refs/heads/main".into(),
            commit: g.commit(root, &[], raw_repo::PLAIN, "c\n", 0),
            root_tree: root.to_owned(),
        }],
    };
    let m = Manifest {
        format_version: 1,
        tier: "t".into(),
        repos: vec![repo("h0/r", &tree), repo("h1/r", &last)],
    };
    corpus::build_index(&m, &g.dir.path().join("idx"))
}

fn server(snap: Arc<dyn IndexSnapshot>, budgets: Budgets) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    Core::with_config(
        Arc::new(StaticSource::new(snap)),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig {
            budgets,
            ..Default::default()
        },
    )
}

fn ask(core: &Core, tool: &str, args: &Value, stop: CancelToken) -> Value {
    tools::call(core, &Principal::user("u"), tool, args, stop)
        .unwrap_or_else(|e| panic!("{tool} {args}: {}", e.to_json()))
        .structured
}

/// The refs that `budget` entries name.
fn out_of_time(v: &Value) -> Vec<&str> {
    let all = v["skipped"].as_array().unwrap();
    all.iter()
        .filter(|e| e["reason"] == "budget")
        .map(|e| e["scope"]["repo"].as_str().unwrap())
        .collect()
}

#[test]
fn walks_look_at_the_clock_at_every_kind_of_place() {
    let g = Repo::new();
    let core = server(
        index(&g),
        Budgets {
            counted_places: 0,
            ..Budgets::default()
        },
    );
    let nowhere = json!({"path": "nowhere/**"});
    for (tool, args, least) in [
        // Every place is left out by the path.
        (
            "search_code",
            json!({"query": "needle", "scope": nowhere}),
            LOOKS,
        ),
        (
            "explain_query",
            json!({"query": "needle", "scope": nowhere}),
            LOOKS,
        ),
        // A file is met, and every other place of it before the next one.
        ("explain_query", json!({"query": "needle"}), LOOKS),
        // The first repository has its rows with a2. The places of each
        // later file are read to see that none can be one, and once more
        // on the way to the next repository.
        (
            "search_code",
            json!({"query": "needle", "per_repo_limit": 1, "k": null}),
            2 * LOOKS,
        ),
    ] {
        let whole = ask(&core, tool, &args, CancelToken::new());
        assert!(out_of_time(&whole).is_empty(), "{whole}");
        // The clock runs out at each look in turn, until it does not
        // before the end.
        let mut looks = 0;
        loop {
            let v = ask(
                &core,
                tool,
                &args,
                CancelToken::deadline_after_checks(looks),
            );
            if out_of_time(&v).is_empty() {
                assert_eq!(v["results"], whole["results"], "{tool} {args} {looks}");
                break;
            }
            assert_eq!(v["complete"], json!(false), "{tool} {args} {looks}");
            assert_eq!(v["truncation_reason"]["kind"], "budget", "{v}");
            assert!(out_of_time(&v).contains(&"h1/r"), "{tool} {args} {looks}");
            let error = {
                let mut args = args.clone();
                args["on_incomplete"] = json!("error");
                let stop = CancelToken::deadline_after_checks(looks);
                tools::call(&core, &Principal::user("u"), tool, &args, stop)
            };
            assert!(error.is_err(), "{tool} {args} {looks}");
            looks += 1;
        }
        assert!(looks >= least, "{tool} {args}: {looks} looks");
    }
}

#[test]
fn a_cancelled_explain_ends() {
    let g = Repo::new();
    let core = server(index(&g), Budgets::default());
    let stop = CancelToken::new();
    stop.cancel();
    let args = json!({"query": "needle", "scope": {"path": "nowhere/**"}});
    let e = tools::call(&core, &Principal::user("u"), "explain_query", &args, stop).unwrap_err();
    assert_eq!(e.to_json()["error"]["code"], "cancelled");
}

/// `explain_query` has the time of the class of the search it explains.
#[test]
fn an_explain_has_the_time_of_its_class() {
    let g = Repo::new();
    let core = server(
        index(&g),
        Budgets {
            wall_interactive: Some(std::time::Duration::ZERO),
            wall_batch: None,
            ..Budgets::default()
        },
    );
    for (k, whole) in [(json!(5), false), (json!(null), true)] {
        let args = json!({"query": "needle", "k": k});
        let v = ask(&core, "explain_query", &args, CancelToken::new());
        assert_eq!(v["complete"], json!(whole), "{v}");
        assert_eq!(out_of_time(&v).is_empty(), whole, "{v}");
    }
}

/// Notes what is read of a snapshot, and whether the clock runs then.
#[derive(Debug)]
struct Watched {
    inner: Arc<dyn IndexSnapshot>,
    token: Mutex<CancelToken>,
    reads: Mutex<Vec<(&'static str, bool)>>,
}

impl Watched {
    fn note(&self, what: &'static str) {
        let on = self.token.lock().unwrap().time_budget().is_some();
        self.reads.lock().unwrap().push((what, on));
    }
}

impl IndexSnapshot for Watched {
    fn internal_generation(&self) -> u64 {
        self.inner.internal_generation()
    }
    fn content_rules(&self) -> &SkipRules {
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
        self.note("plan");
        self.inner.plan(q)
    }
    fn docs_of_refs(&self, refs: &RoaringBitmap) -> anyhow::Result<Arc<RoaringBitmap>> {
        self.note("docs_of_refs");
        self.inner.docs_of_refs(refs)
    }
    fn content(&self, doc: DocId) -> anyhow::Result<&[u8]> {
        self.note("content");
        self.inner.content(doc)
    }
    fn content_len(&self, doc: DocId) -> anyhow::Result<u64> {
        self.inner.content_len(doc)
    }
    fn expander(&self) -> anyhow::Result<Box<dyn OccExpander + '_>> {
        self.note("expander");
        self.inner.expander()
    }
    fn places(
        &self,
        docs: &RoaringBitmap,
        refs: &RoaringBitmap,
    ) -> anyhow::Result<Box<dyn Places + '_>> {
        self.note("places");
        self.inner.places(docs, refs)
    }
    fn repo_count(&self, doc: DocId) -> anyhow::Result<u64> {
        self.note("repo_count");
        self.inner.repo_count(doc)
    }
    fn live_stats(&self) -> anyhow::Result<Arc<LiveStats>> {
        self.note("live_stats");
        self.inner.live_stats()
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

#[test]
fn what_hidden_content_can_slow_down_is_read_off_the_clock() {
    let g = Repo::new();
    let snap = Arc::new(Watched {
        inner: index(&g),
        token: Mutex::default(),
        reads: Mutex::default(),
    });
    let core = server(snap.clone(), Budgets::default());
    let reads = |tool: &str, args: Value| {
        let stop = CancelToken::new();
        *snap.token.lock().unwrap() = stop.clone();
        snap.reads.lock().unwrap().clear();
        ask(&core, tool, &args, stop);
        std::mem::take(&mut *snap.reads.lock().unwrap())
    };
    let walks = |r: &[(&str, bool)]| r.iter().filter(|r| r.0 == "places").count();
    let scope = json!({"path": "a*"});
    for (tool, args) in [
        ("search_code", json!({"query": "needle"})),
        ("search_code", json!({"query": "needle", "k": null})),
        ("search_code", json!({"query": "needle", "scope": scope})),
        ("search_code", json!({"query": "needle", "order": "rank"})),
        (
            "search_code",
            json!({"query": "needle", "per_repo_limit": 1}),
        ),
        (
            "search_code",
            json!({"query": "needle", "mode": "repo_counts"}),
        ),
        ("explain_query", json!({"query": "needle", "scope": scope})),
    ] {
        let r = reads(tool, args.clone());
        assert_eq!(walks(&r), 1, "{tool} {args}: {r:?}");
        let on: BTreeSet<&str> = r.iter().filter(|r| r.1).map(|r| r.0).collect();
        // The files themselves are read on the clock, so it did run.
        let want = match tool {
            "search_code" => BTreeSet::from(["content"]),
            _ => BTreeSet::new(),
        };
        assert_eq!(on, want, "{tool} {args}: {r:?}");
    }

    // `open` order counts the repositories that hold each file, hidden ones
    // too: off the clock, which goes on for the next file.
    let clock = Arc::new(ManualClock::fixed());
    let open = Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        Arc::new(AllVisible::new(clock.now())),
        clock,
        CoreConfig {
            rank: RankConfig {
                profile: ProfileSetting::Open,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let stop = CancelToken::new();
    *snap.token.lock().unwrap() = stop.clone();
    snap.reads.lock().unwrap().clear();
    let args = json!({"query": "needle", "order": "rank", "scope": scope});
    ask(&open, "search_code", &args, stop);
    let r = std::mem::take(&mut *snap.reads.lock().unwrap());
    let counted = r.iter().filter(|r| r.0 == "repo_count").count();
    assert!(counted > 1, "{r:?}");
    assert!(r.iter().all(|r| r.1 == (r.0 == "content")), "{r:?}");

    // An exhaustive search in the interactive class walks twice, but only
    // when all its candidates (nine files of about ten bytes) are more
    // than it may read: here the path leaves fewer.
    let query = json!({"query": "needle", "scope": scope});
    let args: SearchCodeArgs = serde_json::from_value(query).unwrap();
    let program = compile(&args).unwrap().program;
    for (candidate_bytes, all) in [(40, 2), (1 << 20, 1)] {
        let budgets = Budgets {
            candidate_bytes,
            ..Budgets::default()
        };
        let core = server(snap.clone(), budgets);
        let ctx = core.begin(&Principal::user("u"), None).unwrap();
        let scope = ctx.scope_where(None, None, &|_| true).unwrap();
        let opts = RunOpts {
            class: Class::Interactive,
            ..RunOpts::new(None)
        };
        *snap.token.lock().unwrap() = opts.cancel.clone();
        snap.reads.lock().unwrap().clear();
        let o = ctx.run(&program, &scope, &opts).unwrap();
        assert!(o.complete && o.groups.len() == 2);
        let r = std::mem::take(&mut *snap.reads.lock().unwrap());
        assert_eq!(walks(&r), all, "{r:?}");
        assert!(r.iter().all(|r| r.1 == (r.0 == "content")), "{r:?}");
    }
}
