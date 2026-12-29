//! One page of an answer fits the client's limit (`page::PAGE_BYTES`) in
//! the form it is sent in: its text, and its JSON where that is sent too.
//! A page that leaves rows out says so and names the way on, the pages of
//! an answer hold its rows once each and in order, a frozen arm answers as
//! it did, and a page says nothing about what the caller may not see.
#[path = "support/raw_repo.rs"]
mod raw_repo;
#[path = "support/web.rs"]
mod web;

use std::sync::{Arc, OnceLock};

use lanternfish_core::{HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::page::PAGE_BYTES;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{self, IndexSnapshot, StaticSource};
use lanternfish_server::tools::{self, AnswerForm, ToolOutput};
use lanternfish_server::toolset::{Arm, Toolset};
use lanternfish_server::visibility::{RefSetVisibility, Visibility, VisibleView};
use raw_repo::{PLAIN, Repo};
use serde_json::{Value, json};

// ------------------------------------------------------------ the fixture

/// The repository with the large tree, which bob may read.
const BIG: &str = "fixtures/big";
/// Files of [`BIG`] that hold `Needle`.
const NEEDLES: usize = 400;
/// Files of [`BIG`] with one content.
const COPIES: usize = 1100;
/// Branches of [`BIG`] besides `main`.
const BRANCHES: usize = 1100;
/// Branches of [`BIG`] that bob may not see, `refs/heads/a/…`: they sort
/// before every branch he may see.
const HIDDEN_REFS: usize = 60;
/// How long ago the permissions of [`Fx::stale`] were confirmed.
const STALE_S: u64 = 90;
/// Commits of the repository of [`hx`].
const COMMITS: usize = 600;
/// Small repositories of each owner, each with one file that holds
/// `Needle`.
const SMALL: usize = 450;
/// Lines of `long.txt`, and of each of the two `wide` files.
const LONG_LINES: usize = 500;
const WIDE_LINES: usize = 150;

/// The content of the copies: enough lines of their own for a near search.
const COPY: &str = "one content\nin many files\nwith a third line of its own\n\
                    and a fourth that no other file has\nthen a fifth, as distinct\n\
                    a sixth to be sure\nthe seventh\nand the eighth and last\n";

/// What the text of a cut answer says.
const CUT_MARK: &str = "text truncated";

struct Fx {
    /// Keeps the repository.
    _repo: Repo,
    base: String,
    /// The default arm.
    default: Core,
    /// The default arm over HTTP.
    srv: web::Srv,
    /// The default arm with room for any answer: the web UI's calls of it
    /// are not fitted, and give the rows of a whole answer.
    wide: Core,
    /// A live evaluation arm, which offers no cursor.
    live: Core,
    /// A frozen arm.
    frozen: Core,
    /// The `lean` arm, and the same over HTTP.
    lean: Core,
    lean_srv: web::Srv,
    /// The default arm over HTTP, with permissions confirmed [`STALE_S`]
    /// seconds ago: every text has a line that says so.
    stale: web::Srv,
    /// The default arm over a generation that records no counts of the
    /// files it did not index: a `where_else` over content has a
    /// `skipped_hint` there. And the same over HTTP.
    hinted: Core,
    hinted_srv: web::Srv,
    /// The default arm over an index without the repositories and the
    /// branches bob may not read.
    without_hidden: Core,
}

fn pad(c: char, n: usize) -> String {
    c.to_string().repeat(n)
}

fn copy_name(i: usize) -> String {
    format!("dup-{i:04}-{}.txt", pad('d', 40))
}

fn manifest(g: &Repo, base: &str, tip: &str, owners: &[&str], hidden_refs: usize) -> Manifest {
    let tree = |c: &str| g.piped(&["rev-parse", &format!("{c}^{{tree}}")], b"");
    let (base_tree, tip_tree) = (tree(base), tree(tip));
    let entry = |id: String, refs: Vec<RefEntry>| RepoEntry {
        host: id.split('/').next().unwrap().to_owned(),
        repo_id: id,
        clone_url: String::new(),
        mirror_path: g.git_dir.clone(),
        hash_algo: HashAlgo::Sha1,
        default_branch: "refs/heads/main".into(),
        refs,
    };
    let at = |name: String, commit: &str, root_tree: &str| RefEntry {
        name,
        commit: commit.to_owned(),
        root_tree: root_tree.to_owned(),
    };
    let mut repos = Vec::new();
    for owner in owners {
        let mut refs = vec![at("refs/heads/main".into(), tip, &tip_tree)];
        for i in 0..BRANCHES {
            let name = format!("refs/heads/b/{i:04}-{}", pad('b', 30));
            refs.push(at(name, base, &base_tree));
        }
        for i in 0..hidden_refs {
            let name = format!("refs/heads/a/{i:04}-{}", pad('a', 30));
            refs.push(at(name, base, &base_tree));
        }
        refs.sort_by(|a, b| a.name.cmp(&b.name));
        repos.push(entry(format!("{owner}/big"), refs));
        for i in 0..SMALL {
            let id = format!("{owner}/r{i:04}-{}", pad('r', 40));
            repos.push(entry(
                id,
                vec![at("refs/heads/main".into(), base, &base_tree)],
            ));
        }
    }
    let m = Manifest {
        format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
        tier: "fixtures".into(),
        repos,
    };
    m.validate().unwrap();
    m
}

fn core(snap: &Arc<dyn IndexSnapshot>, toolset: Toolset, budgets: Budgets) -> Core {
    core_at(snap, toolset, budgets, 0)
}

/// [`core`] with permissions confirmed `stale_s` seconds ago.
fn core_at(
    snap: &Arc<dyn IndexSnapshot>,
    toolset: Toolset,
    budgets: Budgets,
    stale_s: u64,
) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    // bob: the repositories of one owner, without the `a/` branches.
    let some = &["fixtures/*", "!fixtures/big@refs/heads/a/**"][..];
    let all = &["fixtures/*", "hidden/*"][..];
    let vis = RefSetVisibility::from_rules([("bob", some), ("alice", all)], clock.now()).unwrap();
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        Arc::new(Aged(vis, stale_s)),
        clock,
        CoreConfig {
            toolset,
            budgets,
            ..Default::default()
        },
    )
}

/// The views of the rules, confirmed this many seconds ago.
#[derive(Debug)]
struct Aged(RefSetVisibility, u64);

impl Visibility for Aged {
    fn view(&self, p: &Principal, snap: &dyn IndexSnapshot) -> anyhow::Result<VisibleView> {
        Ok(self.0.view(p, snap)?.with_freshness(self.1, None))
    }
    fn full_view(&self, view: &VisibleView, snap: &dyn IndexSnapshot) -> Option<bool> {
        self.0.full_view(view, snap)
    }
}

/// A generation without the counts of what it did not index
/// (`ref_skip_counts` is the trait's: unknown).
#[derive(Debug)]
struct Uncounted(Arc<dyn IndexSnapshot>);

fn uncounted(snap: &Arc<dyn IndexSnapshot>) -> Arc<dyn IndexSnapshot> {
    Arc::new(Uncounted(snap.clone()))
}

impl IndexSnapshot for Uncounted {
    fn internal_generation(&self) -> u64 {
        self.0.internal_generation()
    }
    fn content_rules(&self) -> &lanternfish_core::SkipRules {
        self.0.content_rules()
    }
    fn repos(&self) -> &[snapshot::RepoInfo] {
        self.0.repos()
    }
    fn refs(&self) -> &[snapshot::RefInfo] {
        self.0.refs()
    }
    fn repo_by_id(&self, id: &str) -> Option<u32> {
        self.0.repo_by_id(id)
    }
    fn ref_by_name(&self, repo: u32, full: &str) -> Option<u32> {
        self.0.ref_by_name(repo, full)
    }
    fn plan(&self, q: &lanternfish_core::Query) -> anyhow::Result<snapshot::Plan> {
        self.0.plan(q)
    }
    fn docs_of_refs(
        &self,
        refs: &roaring::RoaringBitmap,
    ) -> anyhow::Result<Arc<roaring::RoaringBitmap>> {
        self.0.docs_of_refs(refs)
    }
    fn content(&self, doc: snapshot::DocId) -> anyhow::Result<&[u8]> {
        self.0.content(doc)
    }
    fn content_len(&self, doc: snapshot::DocId) -> anyhow::Result<u64> {
        self.0.content_len(doc)
    }
    fn expander(&self) -> anyhow::Result<Box<dyn snapshot::OccExpander + '_>> {
        self.0.expander()
    }
    fn path(&self, path_id: u32) -> anyhow::Result<&str> {
        self.0.path(path_id)
    }
    fn group_order_key(&self, occ: snapshot::Occ) -> anyhow::Result<(u32, u32)> {
        self.0.group_order_key(occ)
    }
    fn blob_key(&self, doc: snapshot::DocId) -> anyhow::Result<lanternfish_core::BlobKey> {
        self.0.blob_key(doc)
    }
    fn doc_of_blob(&self, key: &lanternfish_core::BlobKey) -> Option<snapshot::DocId> {
        self.0.doc_of_blob(key)
    }
    fn lookup(&self, ref_id: u32, path: &str) -> anyhow::Result<Option<snapshot::DocId>> {
        self.0.lookup(ref_id, path)
    }
    fn provenance(&self) -> &str {
        self.0.provenance()
    }
}

fn lean() -> Toolset {
    Toolset::new(Arm::Lean, None).unwrap()
}

fn fx() -> &'static Fx {
    static F: OnceLock<Fx> = OnceLock::new();
    F.get_or_init(|| {
        let (d, ids) = web::cached::with_ids("repo", |d| {
            let g = Repo::new_at(d.join("r.git"));
            let base_tree = g.file("a.txt", "Needle base\n");
            let base = g.commit(&base_tree, &[], PLAIN, "base\n", 1);
            let mut files = vec![("a.txt".to_owned(), g.blob("Needle base\n"))];
            let bodies: Vec<String> = (0..NEEDLES)
                .map(|i| format!("Needle {i} {}\nsecond {i}\n", pad('n', 120)))
                .collect();
            for (i, id) in g.blobs(&bodies).into_iter().enumerate() {
                files.push((format!("src-{i:04}-{}.txt", pad('p', 40)), id));
            }
            let copy = g.blob(COPY);
            files.extend((0..COPIES).map(|i| (copy_name(i), copy.clone())));
            let long: String = (1..=LONG_LINES)
                .map(|i| format!("line {i} {}\n", pad('l', 200)))
                .collect();
            files.push(("long.txt".to_owned(), g.blob(&long)));
            for name in ["wide-a.txt", "wide-b.txt"] {
                let wide: String = (0..WIDE_LINES)
                    .map(|i| format!("Widerow {name} {i} {}\n", pad('w', 200)))
                    .collect();
                files.push((name.to_owned(), g.blob(&wide)));
            }
            let tip = g.commit(
                &g.tree(&files),
                std::slice::from_ref(&base),
                PLAIN,
                "t\n",
                2,
            );
            vec![base, tip]
        });
        let [base, tip] = <[String; 2]>::try_from(ids).unwrap();
        let g = Repo::open(d.join("r.git"));
        let index = |owners: &[&str], hidden_refs: usize| -> Arc<dyn IndexSnapshot> {
            let m = manifest(&g, &base, &tip, owners, hidden_refs);
            web::cached::open(&m)
        };
        let snap = index(&["fixtures", "hidden"], HIDDEN_REFS);
        let fewer = index(&["fixtures"], 0);
        let roomy = Budgets {
            response_bytes: 64 << 20,
            ..Default::default()
        };
        let default = || core(&snap, Toolset::default(), Budgets::default());
        Fx {
            default: default(),
            srv: web::serve(default(), web::tokens(), None, |_| {}),
            wide: core(&snap, Toolset::default(), roomy),
            live: core(
                &snap,
                Toolset::new(Arm::Search, None).unwrap(),
                Budgets::default(),
            ),
            frozen: core(
                &snap,
                Toolset::new(Arm::Search1, None).unwrap(),
                Budgets::default(),
            ),
            without_hidden: core(&fewer, Toolset::default(), Budgets::default()),
            lean: core(&snap, lean(), Budgets::default()),
            lean_srv: web::serve(
                core(&snap, lean(), Budgets::default()),
                web::tokens(),
                None,
                |_| {},
            ),
            hinted: core(&uncounted(&snap), Toolset::default(), Budgets::default()),
            hinted_srv: web::serve(
                core(&uncounted(&snap), Toolset::default(), Budgets::default()),
                web::tokens(),
                None,
                |_| {},
            ),
            stale: web::serve(
                core_at(&snap, Toolset::default(), Budgets::default(), STALE_S),
                web::tokens(),
                None,
                |_| {},
            ),
            base,
            _repo: g,
        }
    })
}

// ------------------------------------------------------------- the calls

fn call_as(core: &Core, who: &str, tool: &str, args: &Value, form: AnswerForm) -> ToolOutput {
    let p = Principal::user(who);
    tools::call_in_form(core, &p, tool, args, CancelToken::new(), false, form)
        .unwrap_or_else(|e| panic!("{tool} {args}: {}", e.to_json()))
}

/// bob's call, as an agent's.
fn call(core: &Core, tool: &str, args: &Value, form: AnswerForm) -> ToolOutput {
    call_as(core, "bob", tool, args, form)
}

/// bob's call as the web UI makes it: not fitted.
fn ui(core: &Core, tool: &str, args: &Value) -> Value {
    let p = Principal::user("bob");
    tools::call_as(core, &p, tool, args, CancelToken::new(), true)
        .unwrap_or_else(|e| panic!("ui {tool} {args}: {}", e.to_json()))
        .structured
}

fn json_len(v: &Value) -> usize {
    serde_json::to_string(v).unwrap().len()
}

/// The rows of an answer of `tool`.
fn rows<'a>(tool: &str, v: &'a Value) -> &'a [Value] {
    let r = &v["results"];
    let list = match tool {
        "search_code" | "glob" => r,
        "list_tree" => &r["entries"],
        "read_file" => &r["lines"],
        "list_refs" => &r["refs"],
        "list_repos" => &r["repos"],
        "compare_revisions" => &r["changes"],
        "where_else" => &r["occurrences"],
        _ => panic!("{tool}"),
    };
    list.as_array().unwrap_or_else(|| panic!("{tool}: {v}"))
}

/// What the form sends of the JSON: all of it, or nothing where the text
/// is sent alone.
fn sent_json(form: AnswerForm, tool: &str, args: &Value, o: &ToolOutput) -> usize {
    if tools::text_alone(form, tool, args, o) {
        0
    } else {
        json_len(&o.structured)
    }
}

/// The page fits in the form it is sent in, its text is whole, and it
/// holds a row. The sizes are printed for the hand-back.
fn assert_fits(form: AnswerForm, tool: &str, args: &Value, o: &ToolOutput) {
    let (text, json) = (o.text.len(), sent_json(form, tool, args, o));
    eprintln!("page_fit size {tool} {form:?} text={text} json={json}");
    assert!(text <= PAGE_BYTES, "{tool} {args}: text of {text} bytes");
    assert!(json <= PAGE_BYTES, "{tool} {args}: JSON of {json} bytes");
    assert!(!o.text.contains(CUT_MARK), "{tool} {args}: the text is cut");
    assert!(o.text_whole, "{tool} {args}: the text is not whole");
    assert!(!rows(tool, &o.structured).is_empty(), "{tool} {args}");
}

/// A page that leaves rows out says so: `complete: false`, `cap`, and a
/// hint.
fn assert_says_cut(tool: &str, v: &Value) -> String {
    assert_eq!(v["complete"], false, "{tool}: {}", v["truncation_reason"]);
    let t = &v["truncation_reason"];
    let named = t["kind"] == "cap"
        || t["also"]
            .as_array()
            .is_some_and(|a| a.contains(&json!("cap")));
    assert!(named, "{tool}: {t}");
    t["hint"].as_str().unwrap().to_owned()
}

/// The arguments of the next page after the answer `v`, or `None` at the
/// end.
fn next_args(tool: &str, args: &Value, v: &Value) -> Option<Value> {
    let mut a = args.clone();
    let r = &v["results"];
    let (key, value) = match tool {
        "search_code" => ("cursor", &v["cursor"]),
        "list_tree" | "compare_revisions" => ("cursor", &r["cursor"]),
        "read_file" => ("offset", &r["next_offset"]),
        "list_repos" => ("after", &r["next_after"]),
        _ => return None,
    };
    if value.is_null() {
        return None;
    }
    a[key] = value.clone();
    Some(a)
}

/// Every page of bob's call on `core`, each checked by `each`.
fn pages(
    core: &Core,
    tool: &str,
    args: &Value,
    form: AnswerForm,
    each: impl Fn(&Value, &ToolOutput),
) -> Vec<Value> {
    let mut out = Vec::new();
    let mut a = args.clone();
    loop {
        assert!(out.len() < 2000, "{tool}: no end");
        let o = call(core, tool, &a, form);
        each(&a, &o);
        let next = next_args(tool, &a, &o.structured);
        out.push(o.structured);
        match next {
            Some(n) => a = n,
            None => return out,
        }
    }
}

/// Every page of the fitted call, each within the limit and each cut one
/// saying so, and the rows of all of them.
fn fitted_rows(core: &Core, tool: &str, args: &Value, form: AnswerForm) -> Vec<Value> {
    let all = pages(core, tool, args, form, |a, o| {
        assert_fits(form, tool, a, o);
        if next_args(tool, a, &o.structured).is_some() {
            assert_says_cut(tool, &o.structured);
        }
    });
    assert!(all.len() > 1, "{tool} {args}: one page");
    all.iter().flat_map(|v| rows(tool, v).to_vec()).collect()
}

/// bob's whole `where_else` answer (the web UI does not call the tool).
fn where_else_whole(args: &Value) -> Value {
    use lanternfish_server::where_else::{WhereArgs, where_else};
    let a: WhereArgs = serde_json::from_value(args.clone()).unwrap();
    let env = where_else(&fx().wide, &Principal::user("bob"), &a, CancelToken::new());
    serde_json::to_value(env.unwrap_or_else(|e| panic!("{}", e.to_json()))).unwrap()
}

/// The rows of the whole answer: the web UI's call on the server with
/// room, following its way on where the tool cuts by a count of its own.
fn whole_rows(tool: &str, args: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let mut a = args.clone();
    loop {
        let v = ui(&fx().wide, tool, &a);
        out.extend(rows(tool, &v).iter().cloned());
        match next_args(tool, &a, &v) {
            Some(n) => a = n,
            None => return out,
        }
    }
}

/// The changes of the files that hold `Needle`, with their patches (the
/// patch of a larger file is a row larger than a page).
fn patches() -> Value {
    json!({"repo": BIG, "base": fx().base, "head": "main", "k": 5000, "patch": true,
           "path_glob": "src-*"})
}

/// The large calls: `(tool, arguments)`, each over thousands of rows or
/// far more bytes than a page.
fn large_calls() -> Vec<(&'static str, Value)> {
    let f = fx();
    vec![
        ("search_code", json!({"query": "Needle", "k": 5000})),
        (
            "search_code",
            json!({"query": "Needle", "k": 5000, "mode": "files"}),
        ),
        (
            "search_code",
            json!({"query": "Needle", "k": 5000, "response_format": "detailed"}),
        ),
        ("glob", json!({"pattern": "**", "k": 5000})),
        ("list_tree", json!({"repo": BIG})),
        ("read_file", json!({"repo": BIG, "path": "long.txt"})),
        ("list_refs", json!({"repo": BIG})),
        ("list_repos", json!({"limit": 500})),
        (
            "compare_revisions",
            json!({"repo": BIG, "base": f.base, "head": "main", "k": 5000}),
        ),
        ("compare_revisions", patches()),
        (
            "where_else",
            json!({"target": {"file": {"repo": BIG, "path": copy_name(0)}}, "k": 5000}),
        ),
    ]
}

const FORMS: [AnswerForm; 2] = [AnswerForm::Both, AnswerForm::Text];

// ------------------------------------------------------- over HTTP (/mcp)

fn mcp(header: bool, tool: &str, args: &Value) -> Value {
    mcp_on(&fx().srv, header, tool, args)
}

fn mcp_on(srv: &web::Srv, header: bool, tool: &str, args: &Value) -> Value {
    let auth = format!("Bearer {}", web::BOB);
    let mut h = vec![
        ("Host", srv.host.as_str()),
        ("Authorization", auth.as_str()),
        ("Content-Type", "application/json"),
        ("Accept", "application/json, text/event-stream"),
        ("MCP-Protocol-Version", "2025-06-18"),
    ];
    if header {
        h.push(("Lanternfish-Answer", "text"));
    }
    let msg = json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call",
                     "params": {"name": tool, "arguments": args}});
    let r = web::raw(&srv.addr, "POST", "/mcp", &h, msg.to_string().as_bytes());
    assert_eq!(r.status, 200, "{}", r.text());
    let v: Value = serde_json::from_slice(&r.body).unwrap();
    assert_eq!(v["result"]["isError"], false, "{v}");
    v["result"].clone()
}

fn sent_text(result: &Value) -> &str {
    let blocks = result["content"].as_array().unwrap();
    assert_eq!(blocks.len(), 1);
    blocks[0]["text"].as_str().unwrap()
}

/// What was sent for one call: the text, and the JSON beside it.
struct Sent {
    text: String,
    json: Option<Value>,
}

impl Sent {
    /// The bytes of the JSON that was sent, none where the text went alone.
    fn json_len(&self) -> usize {
        self.json.as_ref().map_or(0, json_len)
    }
}

/// What `/mcp` of `srv` sends bob for the call, with the header or without.
fn sent(srv: &web::Srv, header: bool, tool: &str, args: &Value) -> Sent {
    let r = mcp_on(srv, header, tool, args);
    Sent {
        text: sent_text(&r).to_owned(),
        json: r.get("structuredContent").cloned(),
    }
}

/// The body `/v1/tools/<tool>` of `srv` sends bob for the call: the JSON
/// of the answer and nothing else.
fn sent_http(srv: &web::Srv, tool: &str, args: &Value) -> Vec<u8> {
    let auth = format!("Bearer {}", web::BOB);
    let h = [
        ("Host", srv.host.as_str()),
        ("Authorization", auth.as_str()),
        ("Content-Type", "application/json"),
    ];
    let path = format!("/v1/tools/{tool}");
    let r = web::raw(&srv.addr, "POST", &path, &h, args.to_string().as_bytes());
    assert_eq!(r.status, 200, "{path}: {}", r.text());
    r.body
}

/// The size of what is sent, on every way an agent's call takes: `/mcp`
/// without the header (the text and the JSON) and with it (the text, and
/// the JSON where the answer keeps it), and `/v1/tools/` (the JSON). Each
/// part is within the page and no text is cut. The sizes are those of the
/// bytes that went out, not of an answer made again for the test. Returns
/// the answer `/mcp` sent without the header.
fn assert_sent_fits(srv: &web::Srv, tool: &str, args: &Value) -> Value {
    let both = sent(srv, false, tool, args);
    let with = sent(srv, true, tool, args);
    for (form, s) in [("both", &both), ("text", &with)] {
        let (text, json) = (s.text.len(), s.json_len());
        eprintln!("page_fit sent {tool} {form} text={text} json={json}");
        assert!(text <= PAGE_BYTES, "{tool} {args} {form}: text of {text}");
        assert!(json <= PAGE_BYTES, "{tool} {args} {form}: JSON of {json}");
        assert!(!s.text.contains(CUT_MARK), "{tool} {args} {form}: cut");
    }
    let body = sent_http(srv, tool, args).len();
    eprintln!("page_fit sent {tool} /v1/tools json={body}");
    assert!(
        body <= PAGE_BYTES,
        "{tool} {args}: /v1/tools body of {body}"
    );
    both.json
        .unwrap_or_else(|| panic!("{tool} {args}: no JSON without the header"))
}

/// Default arm, several hundred matching files and a large `k`, without
/// the header: the text and the compact JSON are each within the limit.
#[test]
fn a_large_search_fits_in_both_forms() {
    for mode in ["matches", "files"] {
        let args = json!({"query": "Needle", "k": 5000, "mode": mode});
        let r = mcp(false, "search_code", &args);
        let (text, v) = (sent_text(&r), &r["structuredContent"]);
        assert!(rows("search_code", v).len() > 20, "{mode}");
        assert!(
            text.len() <= PAGE_BYTES,
            "{mode}: text of {} bytes",
            text.len()
        );
        assert!(
            json_len(v) <= PAGE_BYTES,
            "{mode}: JSON of {} bytes",
            json_len(v)
        );
        assert!(!text.contains(CUT_MARK), "{mode}");
        assert!(v["cursor"].is_string(), "{mode}");
        assert_says_cut("search_code", v);
    }
}

/// The same call with the header: the text is within the limit and whole,
/// and nothing else is sent. It holds more rows than the page in both
/// forms, which the JSON limits.
#[test]
fn a_large_search_fits_as_text_alone() {
    for mode in ["matches", "files"] {
        let args = json!({"query": "Needle", "k": 5000, "mode": mode});
        let r = mcp(true, "search_code", &args);
        let text = sent_text(&r);
        assert!(r.get("structuredContent").is_none(), "{mode}");
        assert!(
            text.len() <= PAGE_BYTES,
            "{mode}: text of {} bytes",
            text.len()
        );
        assert!(!text.contains(CUT_MARK), "{mode}");
        assert!(
            text.contains("\ncursor: lfc1."),
            "{mode}: {}",
            &text[text.len() - 600..]
        );
        assert!(text.contains("\ncomplete: false"), "{mode}");
        // Whole: the same page in both forms of one server has these rows,
        // and the text names each.
        let o = call(&fx().default, "search_code", &args, AnswerForm::Text);
        assert!(o.text_whole && o.text.len() <= PAGE_BYTES, "{mode}");
        let listed = rows("search_code", &o.structured);
        for row in listed {
            let at = format!(
                "{}@{}:{}",
                row["repo"].as_str().unwrap(),
                row["ref"].as_str().unwrap(),
                row["path"].as_str().unwrap()
            );
            assert!(o.text.contains(&at), "{mode}: {at}");
        }
        let both = call(&fx().default, "search_code", &args, AnswerForm::Both);
        assert!(
            listed.len() > rows("search_code", &both.structured).len(),
            "{mode}"
        );
    }
}

// ------------------------------------------------------------ every row

/// Following the cursor to the end returns exactly the rows of the same
/// search with `k: null`, each once, in order.
#[test]
fn the_pages_of_a_search_hold_its_rows_once_and_in_order() {
    for mode in ["matches", "files"] {
        let whole = ui(
            &fx().wide,
            "search_code",
            &json!({"query": "Needle", "k": null, "mode": mode}),
        );
        assert_eq!(whole["complete"], true, "{mode}");
        let whole = rows("search_code", &whole);
        assert_eq!(whole.len(), NEEDLES + 1 + SMALL, "{mode}");
        for (k, form) in [
            (json!(5000), AnswerForm::Both),
            (json!(null), AnswerForm::Text),
            (json!(70), AnswerForm::Both),
        ] {
            let args = json!({"query": "Needle", "k": k, "mode": mode});
            let all = pages(&fx().default, "search_code", &args, form, |_, _| {});
            let got: Vec<Value> = all
                .iter()
                .flat_map(|v| rows("search_code", v).to_vec())
                .collect();
            assert_eq!(got.len(), whole.len(), "{mode} {k}");
            assert!(got == whole, "{mode} {k}: the rows differ");
            assert_eq!(all.last().unwrap()["complete"], true, "{mode} {k}");
        }
    }
}

/// A file whose 500 lines are far more than a page: the window fits,
/// `next_offset` is the first line it does not hold, and reading on
/// returns every line once.
#[test]
fn read_file_stops_where_the_page_is_full() {
    let args = json!({"repo": BIG, "path": "long.txt"});
    for form in FORMS {
        let first = call(&fx().default, "read_file", &args, form);
        assert_fits(form, "read_file", &args, &first);
        let hint = assert_says_cut("read_file", &first.structured);
        assert!(hint.contains("next_offset"), "{hint}");
        let shown = rows("read_file", &first.structured).len() as u64;
        assert_eq!(first.structured["results"]["next_offset"], shown + 1);
        assert!(
            first
                .text
                .contains(&format!("\nnext_offset: {}\n", shown + 1))
        );
        let lines = fitted_rows(&fx().default, "read_file", &args, form);
        let numbers: Vec<u64> = lines.iter().map(|l| l[0].as_u64().unwrap()).collect();
        assert_eq!(numbers, (1..=LONG_LINES as u64).collect::<Vec<_>>());
        assert!(lines == whole_rows("read_file", &args));
    }
}

/// `glob`, `list_refs` and `where_else` over thousands of rows: the page
/// fits, says that it is cut, and its hint names what to narrow. Its rows
/// are the first of the whole answer.
#[test]
fn a_tool_without_a_cursor_keeps_the_rows_that_fit() {
    let copies = json!({"target": {"file": {"repo": BIG, "path": copy_name(0)}}, "k": 5000});
    let cases: [(&str, Value, &[&str]); 3] = [
        (
            "glob",
            json!({"pattern": "**", "k": 5000}),
            &["pattern", "scope", "k"],
        ),
        ("list_refs", json!({"repo": BIG}), &["glob", "kind"]),
        ("where_else", copies, &["scope", "refs", "k"]),
    ];
    for (tool, args, names) in cases {
        let whole = match tool {
            "where_else" => where_else_whole(&args),
            _ => ui(&fx().wide, tool, &args),
        };
        assert!(rows(tool, &whole).len() >= 1000, "{tool}");
        for form in FORMS {
            for core in [&fx().default, &fx().live] {
                // The `search` arm has no `where_else`.
                if tool == "where_else" && std::ptr::eq(core, &fx().live) {
                    continue;
                }
                let o = call(core, tool, &args, form);
                assert_fits(form, tool, &args, &o);
                let hint = assert_says_cut(tool, &o.structured);
                assert_eq!(o.structured["truncation_reason"]["kind"], "cap", "{tool}");
                for name in names {
                    let word = |w: &str| w.trim_matches(|c: char| !c.is_alphanumeric()) == *name;
                    let named = hint.split([' ', '.']).any(word);
                    assert!(named, "{tool}: {hint:?} does not name {name}");
                }
                let got = rows(tool, &o.structured);
                assert!(got.len() >= 50, "{tool}: {} rows", got.len());
                assert!(got == &rows(tool, &whole)[..got.len()], "{tool}");
                assert!(o.text.contains("\ncomplete: false"), "{tool}");
                assert!(o.structured["cursor"].is_null(), "{tool}");
            }
        }
        // What the whole answer counts, a page counts.
        if tool == "where_else" {
            let o = call(&fx().default, tool, &args, AnswerForm::Both);
            assert_eq!(o.structured["results"]["occurrence_count"], COPIES);
        }
    }
}

/// `list_repos`, `compare_revisions` and `list_tree` over large fixtures:
/// every page fits and the pages together hold every row once, in order.
#[test]
fn the_pages_of_a_listing_hold_its_rows_once_and_in_order() {
    let base = &fx().base;
    let cases = [
        ("list_repos", json!({"limit": 500}), SMALL + 1),
        ("list_repos", json!({}), SMALL + 1),
        (
            "compare_revisions",
            json!({"repo": BIG, "base": base, "head": "main", "k": 5000}),
            NEEDLES + COPIES + 3,
        ),
        ("compare_revisions", patches(), NEEDLES),
    ];
    for (tool, args, count) in cases {
        let whole = whole_rows(tool, &args);
        assert_eq!(whole.len(), count, "{tool}");
        for form in FORMS {
            let got = fitted_rows(&fx().default, tool, &args, form);
            assert_eq!(got.len(), whole.len(), "{tool} {args}");
            assert!(got == whole, "{tool} {args}: the rows differ");
        }
    }
    // The web UI's `list_tree` has no cursor: the names are the fixture's.
    let args = json!({"repo": BIG});
    let mut names: Vec<String> = ["a.txt", "long.txt", "wide-a.txt", "wide-b.txt"]
        .map(String::from)
        .into();
    names.extend((0..COPIES).map(copy_name));
    names.extend((0..NEEDLES).map(|i| format!("src-{i:04}-{}.txt", pad('p', 40))));
    names.sort();
    for form in FORMS {
        let got = fitted_rows(&fx().default, "list_tree", &args, form);
        let got: Vec<&str> = got.iter().map(|e| e["path"].as_str().unwrap()).collect();
        assert!(got == names, "list_tree: the entries differ");
    }
    // A live evaluation arm pages `compare_revisions` too; its `list_tree`
    // has no cursor and keeps the entries that fit.
    let args = json!({"repo": BIG, "base": base, "head": "main", "k": 5000});
    let got = fitted_rows(&fx().live, "compare_revisions", &args, AnswerForm::Both);
    assert!(got == whole_rows("compare_revisions", &args));
    let args = json!({"repo": BIG});
    let o = call(&fx().live, "list_tree", &args, AnswerForm::Both);
    assert_fits(AnswerForm::Both, "list_tree", &args, &o);
    let hint = assert_says_cut("list_tree", &o.structured);
    assert!(
        hint.contains("deeper path") && !hint.contains("cursor"),
        "{hint}"
    );
    assert!(o.structured["results"]["cursor"].is_null());
}

/// On the listed tools of the default arm, and of a live evaluation arm,
/// no answer of the large fixtures is cut in its text, and every one fits.
#[test]
fn no_answer_of_the_large_fixtures_is_cut_in_its_text() {
    for (tool, args) in large_calls() {
        for form in FORMS {
            let o = call(&fx().default, tool, &args, form);
            assert_fits(form, tool, &args, &o);
            // The `search` arm has neither.
            if matches!(tool, "list_repos" | "where_else") {
                continue;
            }
            let o = call(&fx().live, tool, &args, form);
            assert_fits(form, tool, &args, &o);
            assert_says_cut(tool, &o.structured);
        }
    }
}

// ---------------------------------------------------------- what stays

/// An answer without what a server makes anew for each: the snapshot and
/// the cursors.
fn settled(o: &ToolOutput) -> String {
    let mut v = o.structured.clone();
    v["snapshot"] = Value::Null;
    let both = format!("{}\n{}", serde_json::to_string(&v).unwrap(), o.text);
    let mut out = String::new();
    let mut rest = both.as_str();
    while let Some(at) = ["lfc1.", "lfs1."].iter().filter_map(|p| rest.find(p)).min() {
        out.push_str(&rest[..at]);
        out.push_str("<token>");
        let token = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-');
        rest = rest[at..].trim_start_matches(token);
    }
    out + rest
}

/// A frozen arm answers the large calls as it did before pages were
/// fitted: byte for byte, by a digest recorded then.
#[test]
fn a_frozen_arm_answers_as_before() {
    let f = fx();
    let calls = [
        ("search_code", json!({"query": "Needle", "k": 5000})),
        (
            "search_code",
            json!({"query": "Needle", "k": 5000, "mode": "files"}),
        ),
        ("glob", json!({"pattern": "**", "k": 5000})),
        ("list_tree", json!({"repo": BIG})),
        ("read_file", json!({"repo": BIG, "path": "long.txt"})),
        ("list_refs", json!({"repo": BIG})),
        (
            "compare_revisions",
            json!({"repo": BIG, "base": f.base, "head": "main", "k": 5000}),
        ),
    ];
    let mut all = blake3::Hasher::new();
    for (tool, args) in &calls {
        let o = call(&f.frozen, tool, args, AnswerForm::Both);
        let s = settled(&o);
        assert!(!s.contains("lfs1.") && !s.contains("lfc1."), "{tool}");
        eprintln!(
            "page_fit frozen {tool} text={} json={}",
            o.text.len(),
            json_len(&o.structured)
        );
        all.update(&(s.len() as u64).to_le_bytes());
        all.update(s.as_bytes());
        // The header changes nothing of a frozen arm's answer.
        let t = call(&f.frozen, tool, args, AnswerForm::Text);
        assert_eq!(settled(&t), s, "{tool}");
    }
    // The control: these answers are larger than a page, and were.
    let o = call(&f.frozen, "search_code", &calls[0].1, AnswerForm::Both);
    assert!(json_len(&o.structured) > 2 * PAGE_BYTES);
    assert!(o.text.contains(CUT_MARK));
    assert_eq!(
        all.finalize().to_hex().as_str(),
        FROZEN_DIGEST,
        "a frozen arm's answer changed"
    );
}

/// Recorded on the commit before the text of an answer said more than it had
/// (38e11c5, by these calls over this fixture run there): a frozen arm's JSON
/// and text are what they were then.
const FROZEN_DIGEST: &str = "ea8c89a58941275331400611da8786aef6dc9f39f8725b002b4f556d0019c842";

/// One row larger than a page is returned alone and whole: the known
/// limit ([`WHOLE_ROW_BYTES`] of `search_code`, 64 KiB).
#[test]
fn one_row_larger_than_a_page_is_returned_alone_and_whole() {
    let args = json!({"query": "Widerow", "k": 10, "lines_per_file": WIDE_LINES});
    for form in FORMS {
        let all = pages(&fx().default, "search_code", &args, form, |a, o| {
            let got = rows("search_code", &o.structured);
            assert_eq!(got.len(), 1, "{a}");
            let row = &got[0];
            assert!(
                json_len(row) > PAGE_BYTES,
                "the row is {} bytes",
                json_len(row)
            );
            assert_eq!(row["lines"].as_array().unwrap().len(), WIDE_LINES);
            assert_eq!(row["lines_omitted"].as_u64().unwrap_or(0), 0);
            assert_eq!(row["cut_lines"].as_u64().unwrap_or(0), 0);
            assert!(o.text.len() > PAGE_BYTES);
            assert!(!o.text.contains(CUT_MARK) && o.text_whole);
            let last = row["lines"][WIDE_LINES - 1][1].as_str().unwrap();
            assert!(o.text.contains(last));
        });
        let paths: Vec<&str> = all
            .iter()
            .map(|v| v["results"][0]["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["wide-a.txt", "wide-b.txt"]);
        assert_eq!(all[1]["complete"], true);
    }
}

/// The same of `compare_revisions` with patches: a page keeps one row
/// whatever its size, and a patch larger than a page is that row.
#[test]
fn one_patch_larger_than_a_page_is_returned_alone_and_whole() {
    let args = json!({"repo": BIG, "base": fx().base, "head": "main", "patch": true,
                      "path_glob": "wide-*"});
    for form in FORMS {
        let all = pages(&fx().default, "compare_revisions", &args, form, |a, o| {
            let got = rows("compare_revisions", &o.structured);
            assert_eq!(got.len(), 1, "{a}");
            let patch = got[0]["patch"].as_str().unwrap();
            assert!(
                patch.len() > PAGE_BYTES,
                "the patch is {} bytes",
                patch.len()
            );
            assert_eq!(
                patch.lines().filter(|l| l.starts_with('+')).count(),
                WIDE_LINES
            );
            assert!(got[0]["reason"].is_null());
            assert!(!o.text.contains(CUT_MARK) && o.text_whole);
            assert!(o.text.contains(patch.lines().last().unwrap()));
            // Nothing of the page says that its text is cut.
            let hint = o.structured["truncation_reason"]["hint"].as_str();
            assert!(hint.is_none_or(|h| !h.contains("text is cut")), "{hint:?}");
        });
        let paths: Vec<&str> = all
            .iter()
            .map(|v| v["results"]["changes"][0]["path"].as_str().unwrap())
            .collect();
        assert_eq!(paths, ["wide-a.txt", "wide-b.txt"]);
        assert_eq!(all[1]["complete"], true);
    }
}

// --------------------------------------------------------------- no leak

/// Every string of `v` that names a repository.
fn repos_named(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                match x {
                    Value::String(s) if k == "repo" => out.push(s.clone()),
                    _ => repos_named(x, out),
                }
            }
        }
        Value::Array(a) => a.iter().for_each(|x| repos_named(x, out)),
        _ => {}
    }
}

/// bob may read `fixtures/*` only. Every fitted page of every listed tool
/// holds rows he may see and no others, and it is, counts and hints
/// included, the page of a server whose index never held the rest.
#[test]
fn a_fitted_page_says_nothing_of_what_the_caller_may_not_see() {
    let f = fx();
    // The control: the rest is there, and alice gets it.
    let args = json!({"query": "Needle", "k": null, "mode": "files"});
    let alice = pages_as("alice", &f.default, "search_code", &args);
    let hers: usize = alice
        .iter()
        .map(|o| rows("search_code", &o.structured).len())
        .sum();
    assert_eq!(hers, 2 * (NEEDLES + 1 + SMALL));
    assert!(alice.iter().any(|o| o.text.contains("hidden/big@")));
    for (tool, args) in large_calls() {
        for form in FORMS {
            let here = pages_in(&f.default, tool, &args, form);
            let there = pages_in(&f.without_hidden, tool, &args, form);
            assert_eq!(here.len(), there.len(), "{tool} {args}: pages");
            for (a, b) in here.iter().zip(&there) {
                assert!(!a.text.contains("hidden"), "{tool} {args}");
                let mut named = Vec::new();
                repos_named(&a.structured, &mut named);
                assert!(!named.is_empty(), "{tool}");
                assert!(
                    named.iter().all(|r| r.starts_with("fixtures/")),
                    "{tool} {args}"
                );
                assert!(settled(a) == settled(b), "{tool} {args}: a page differs");
            }
        }
    }
}

fn pages_in(core: &Core, tool: &str, args: &Value, form: AnswerForm) -> Vec<ToolOutput> {
    let mut out = Vec::new();
    let mut a = args.clone();
    loop {
        let o = call(core, tool, &a, form);
        let next = next_args(tool, &a, &o.structured);
        out.push(o);
        match next {
            Some(n) => a = n,
            None => return out,
        }
    }
}

fn pages_as(who: &str, core: &Core, tool: &str, args: &Value) -> Vec<ToolOutput> {
    let mut out = Vec::new();
    let mut a = args.clone();
    loop {
        let o = call_as(core, who, tool, &a, AnswerForm::Both);
        let next = next_args(tool, &a, &o.structured);
        out.push(o);
        match next {
            Some(n) => a = n,
            None => return out,
        }
    }
}

// ------------------------------------------------- the size of what is sent

/// Every fitted tool over the large fixtures, as it is sent: each way an
/// agent's call takes, both forms, and every page that `/mcp` hands on.
#[test]
fn every_fitted_tool_is_within_the_page_as_it_is_sent() {
    let f = fx();
    let large = large_calls().into_iter().map(|c| (&f.srv, c));
    let hinted = hinted_where_else().into_iter().map(|c| (&f.hinted_srv, c));
    for (srv, (tool, args)) in large.chain(hinted) {
        let mut a = args.clone();
        let mut n = 0;
        loop {
            let v = assert_sent_fits(srv, tool, &a);
            assert!(!rows(tool, &v).is_empty(), "{tool} {a}");
            n += 1;
            // The first pages of each: the rest are the same code.
            match next_args(tool, &a, &v).filter(|_| n < 3) {
                Some(next) => a = next,
                None => break,
            }
        }
    }
}

/// `where_else` calls whose answer has a `skipped_hint`: a snippet, and a
/// near search, each over more than a thousand rows.
fn hinted_where_else() -> Vec<(&'static str, Value)> {
    let file = json!({"file": {"repo": BIG, "path": copy_name(0)}});
    vec![
        (
            "where_else",
            json!({"target": {"snippet": "one content\nin many files"}, "k": 5000}),
        ),
        (
            "where_else",
            json!({"target": file, "mode": "near", "k": 5000}),
        ),
    ]
}

/// A snippet and a near `where_else` have a hint in their facts that an
/// exact file target has not. The page is measured with it: the text and
/// the compact JSON are each within the page, in both forms.
#[test]
fn where_else_with_a_hint_fits_the_page() {
    for (tool, args) in hinted_where_else() {
        let whole = where_else_whole(&args);
        assert!(rows(tool, &whole).len() >= 1000, "{args}");
        for form in FORMS {
            let o = call(&fx().hinted, tool, &args, form);
            let hint = o.structured["skipped_hint"].as_str();
            let hint = hint.unwrap_or_else(|| panic!("{args}: no skipped_hint"));
            assert!(o.text.contains(&format!("\nnote: {hint}\n")), "{args}");
            assert_fits(form, tool, &args, &o);
            assert_says_cut(tool, &o.structured);
            let got = rows(tool, &o.structured);
            assert!(got.len() >= 50, "{args}: {} rows", got.len());
            assert!(got == &rows(tool, &whole)[..got.len()], "{args}");
            // To the brim: the next row would not have fitted.
            let next = &rows(tool, &whole)[got.len()];
            let over = match form {
                AnswerForm::Both => json_len(&o.structured) + json_len(next) + 1 > PAGE_BYTES,
                // A row of the text is at least its three names.
                AnswerForm::Text => {
                    let name = |k: &str| next[k].as_str().unwrap().len();
                    o.text.len() + name("repo") + name("ref") + name("path") > PAGE_BYTES
                }
            };
            assert!(over, "{args} {form:?}: the page is not full");
        }
        assert_sent_fits(&fx().hinted_srv, tool, &args);
    }
}

/// A line in the facts of every answer (the age of the permissions) is in
/// the measure too.
#[test]
fn a_page_with_stale_permissions_is_within_the_page_as_it_is_sent() {
    let srv = &fx().stale;
    for (tool, args) in large_calls() {
        let v = assert_sent_fits(srv, tool, &args);
        assert_eq!(v["perm_staleness_s"], STALE_S, "{tool}");
        let text = sent(srv, true, tool, &args).text;
        // The detailed text is the JSON.
        let line = match args["response_format"].as_str() {
            Some("detailed") => format!("\"perm_staleness_s\": {STALE_S}"),
            _ => format!("\nnote: permissions were last confirmed {STALE_S} s ago\n"),
        };
        assert!(text.contains(&line), "{tool} {args}");
    }
}

// ------------------------------------------------------------ the lean arm

/// The `lean` arm is no frozen copy: a large `search_code` answer fits the
/// page as it is sent, and its cursor returns every row once, in order.
#[test]
fn a_large_search_on_the_lean_arm_fits_and_its_cursor_returns_every_row() {
    let f = fx();
    assert!(Arm::Lean.frozen_copy().is_none());
    for mode in ["matches", "files"] {
        let args = json!({"query": "Needle", "k": 5000, "mode": mode});
        let v = assert_sent_fits(&f.lean_srv, "search_code", &args);
        assert!(v["cursor"].is_string(), "{mode}");
        assert_says_cut("search_code", &v);
        let whole = ui(
            &f.wide,
            "search_code",
            &json!({"query": "Needle", "k": null, "mode": mode}),
        );
        let whole = rows("search_code", &whole);
        assert_eq!(whole.len(), NEEDLES + 1 + SMALL, "{mode}");
        for form in FORMS {
            let got = fitted_rows(&f.lean, "search_code", &args, form);
            assert_eq!(got.len(), whole.len(), "{mode} {form:?}");
            assert!(got == whole, "{mode} {form:?}: the rows differ");
        }
    }
}

// ------------------------------------------------------------ /v1/tools/

/// `/v1/tools/<tool>` sends the JSON of the same page: a large search is
/// within the page, says that it is cut, and its cursor returns every row
/// once, in order.
#[test]
fn the_http_tools_path_is_fitted_to_the_same_page() {
    let srv = &fx().srv;
    let whole = ui(
        &fx().wide,
        "search_code",
        &json!({"query": "Needle", "k": null, "mode": "files"}),
    );
    let whole = rows("search_code", &whole);
    let mut a = json!({"query": "Needle", "k": 5000, "mode": "files"});
    let (mut got, mut pages) = (Vec::new(), 0);
    loop {
        let body = sent_http(srv, "search_code", &a);
        assert!(body.len() <= PAGE_BYTES, "a body of {} bytes", body.len());
        let v: Value = serde_json::from_slice(&body).unwrap();
        // The page `/mcp` sends without the header holds the same rows.
        if pages == 0 {
            let same = mcp(false, "search_code", &a);
            let same = rows("search_code", &same["structuredContent"]);
            assert!(rows("search_code", &v) == same);
            assert!(same.len() > 20);
        }
        got.extend(rows("search_code", &v).iter().cloned());
        pages += 1;
        match next_args("search_code", &a, &v) {
            Some(next) => {
                assert_says_cut("search_code", &v);
                a = next;
            }
            None => break,
        }
    }
    assert!(pages > 1);
    assert!(got == whole, "the rows differ");
    // A tool without a cursor names what to narrow there too.
    let args = json!({"pattern": "**", "k": 5000});
    let body = sent_http(srv, "glob", &args);
    assert!(body.len() <= PAGE_BYTES, "a body of {} bytes", body.len());
    let v: Value = serde_json::from_slice(&body).unwrap();
    let hint = assert_says_cut("glob", &v);
    assert!(
        hint.contains("pattern") && !hint.contains("cursor"),
        "{hint}"
    );
}

// ----------------------------------------------------- a search over commits

struct Hx {
    repo: Repo,
    tip: String,
}

impl Hx {
    /// A server of its own over the repository: the default arm with the
    /// history tools, which no other arm serves. Each walk that is not
    /// followed to its end keeps its place in the server it began on, so
    /// the walks of one test do not take the room of another's.
    fn core(&self) -> Core {
        self.repo.core(&self.tip)
    }
}

/// One repository of [`COMMITS`] commits with long subjects.
fn hx() -> &'static Hx {
    static H: OnceLock<Hx> = OnceLock::new();
    H.get_or_init(|| {
        let (d, mut tip) = web::cached::with_ids("commits", |d| {
            let g = Repo::new_at(d.join("r.git"));
            let tree = g.file("a.txt", "x\n");
            let subject = |i: usize| format!("change {i:04} {}\n", pad('s', 150));
            let all: Vec<_> = (0..COMMITS).map(|i| (subject(i), i)).collect();
            vec![g.commits(&tree, PLAIN, &all)]
        });
        Hx {
            tip: tip.remove(0),
            repo: Repo::open(d.join("r.git")),
        }
    })
}

/// The commit a row of a search over commits is of.
fn commit_of(row: &Value) -> String {
    let id = row["commit"].as_str().or(row["commit"]["id"].as_str());
    id.unwrap_or_else(|| panic!("{row}")).to_owned()
}

/// `search_code` over commits (`order: history`) is a page of
/// `search_code` like any other: the text and the JSON, which is always
/// sent with it, are each within the page, in the concise and in the
/// detailed format, and the cursor returns every commit once. (No frozen
/// arm serves the history tools.)
#[test]
fn a_search_over_commits_fits_the_page() {
    let h = hx();
    for format in ["concise", "detailed"] {
        let args = json!({"query": "type:commit", "syntax": "zoekt", "k": 5000,
                          "response_format": format});
        // As it is sent, each way.
        let srv = web::serve(h.core(), web::tokens(), None, |_| {});
        let v = assert_sent_fits(&srv, "search_code", &args);
        assert_eq!(v["order"], "history", "{format}");
        assert!(v["cursor"].is_string(), "{format}");
        assert_eq!(v["complete"], false, "{format}");
        // The header takes no JSON off an answer over commits.
        let srv = web::serve(h.core(), web::tokens(), None, |_| {});
        assert!(sent(&srv, true, "search_code", &args).json.is_some());
        {
            for form in FORMS {
                let core = &h.core();
                let mut seen = Vec::new();
                let sizes = std::cell::RefCell::new(Vec::new());
                let all = pages(core, "search_code", &args, form, |a, o| {
                    let (text, json) = (o.text.len(), json_len(&o.structured));
                    sizes.borrow_mut().push(text.max(json));
                    assert!(text <= PAGE_BYTES, "{a}: text of {text} bytes");
                    assert!(json <= PAGE_BYTES, "{a}: JSON of {json} bytes");
                    assert!(!o.text.contains(CUT_MARK), "{a}: the text is cut");
                });
                assert!(all.len() > 4, "{format}: {} pages", all.len());
                for v in &all {
                    seen.extend(rows("search_code", v).iter().map(commit_of));
                }
                assert_eq!(seen.len(), COMMITS, "{format} {form:?}");
                seen.sort();
                seen.dedup();
                assert_eq!(seen.len(), COMMITS, "{format} {form:?}: a commit twice");
                // A page is full: the larger of its two parts is not much
                // under the page.
                let first = sizes.borrow()[0];
                assert!(first > PAGE_BYTES * 9 / 10, "{format}: a page of {first}");
            }
        }
    }
}

// ------------------------------------------------------------ full pages

/// A page of `list_repos` is the largest that fits, as the other tools'
/// are: the first row of the next page would not have fitted.
#[test]
fn a_page_of_list_repos_is_full() {
    let args = json!({"limit": 500});
    for form in FORMS {
        let all = pages_in(&fx().default, "list_repos", &args, form);
        assert!(all.len() > 1, "{form:?}");
        for pair in all.windows(2) {
            let (page, next) = (&pair[0], &rows("list_repos", &pair[1].structured)[0]);
            assert_fits(form, "list_repos", &args, page);
            let over = match form {
                AnswerForm::Both => json_len(&page.structured) + json_len(next) + 1 > PAGE_BYTES,
                // A row of the text is its id, its state and its default
                // ref: more than half the id's bytes again.
                AnswerForm::Text => {
                    let line = next["repo"].as_str().unwrap().len() * 3 / 2;
                    page.text.len() + line > PAGE_BYTES
                }
            };
            assert!(
                over,
                "{form:?}: a page of {} rows, text {} and JSON {}, has room for the next row",
                rows("list_repos", &page.structured).len(),
                page.text.len(),
                json_len(&page.structured)
            );
        }
    }
}

// ------------------------------------------------------------ hidden refs

/// bob may read `fixtures/big` but not its `a/` branches. `list_refs`
/// gives him pages, counts and hints byte-equal to those of a server whose
/// index never held those branches, whatever the listing is narrowed to.
#[test]
fn list_refs_says_nothing_of_a_ref_the_caller_may_not_see() {
    let f = fx();
    let hidden = format!("refs/heads/a/0000-{}", pad('a', 30));
    // The control: the branches are there, first in the listing, and
    // alice gets them.
    let all = json!({"repo": BIG});
    let hers = call_as(&f.default, "alice", "list_refs", &all, AnswerForm::Both);
    assert_eq!(hers.structured["results"]["refs"][0]["name"], hidden);
    let hers = call_as(
        &f.default,
        "alice",
        "list_refs",
        &json!({"repo": BIG, "glob": "refs/heads/a/**"}),
        AnswerForm::Both,
    );
    assert_eq!(rows("list_refs", &hers.structured).len(), HIDDEN_REFS);
    let calls = [
        all,
        json!({"repo": BIG, "kind": "branch"}),
        json!({"repo": BIG, "glob": "refs/heads/a/**"}),
        json!({"repo": BIG, "glob": "refs/heads/*/0000-*"}),
        json!({"repo": BIG, "glob": "refs/heads/a/**", "response_format": "detailed"}),
        json!({"repo": BIG, "contains_commit": f.base}),
        json!({"repo": BIG, "contains_commit": f.base, "glob": "refs/heads/a/**"}),
    ];
    for args in &calls {
        for form in FORMS {
            let here = call(&f.default, "list_refs", args, form);
            let there = call(&f.without_hidden, "list_refs", args, form);
            assert!(!here.text.contains("refs/heads/a/"), "{args}");
            let names = rows("list_refs", &here.structured);
            assert!(
                names
                    .iter()
                    .all(|r| !r["name"].as_str().unwrap().starts_with("refs/heads/a/")),
                "{args}"
            );
            assert!(settled(&here) == settled(&there), "{args} {form:?}");
            assert_eq!(
                tools::text_alone(form, "list_refs", args, &here),
                tools::text_alone(form, "list_refs", args, &there),
                "{args}"
            );
        }
    }
    // The first page of the whole listing is cut, and starts at the first
    // branch he may see.
    let o = call(&f.default, "list_refs", &calls[0], AnswerForm::Both);
    assert_says_cut("list_refs", &o.structured);
    let first = o.structured["results"]["refs"][0]["name"].as_str().unwrap();
    assert!(first.starts_with("refs/heads/b/0000-"), "{first}");
    // The same of every other fitted tool that reads refs of the
    // repository: nothing of an answer names such a branch.
    for (tool, args) in large_calls() {
        let o = call(&f.default, tool, &args, AnswerForm::Both);
        let all = format!("{}\n{}", o.structured, o.text);
        assert!(!all.contains("refs/heads/a/"), "{tool} {args}");
    }
}
