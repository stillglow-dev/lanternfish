//! A build of many refs through the cache: it holds what the refs have in
//! common once, and its graph is the one of a build without a cache.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use lanternfish_core::{HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_deps::store::{GraphWriter, open_read_only};
use lanternfish_deps::{
    Corpus, DiagCode, EcosystemParser, ExtractCache, Limits, SnapshotResult, default_parsers,
    extract_corpus_with, extract_snapshot, extract_snapshot_cached, resolve,
};

thread_local! {
    static HELD: Cell<i64> = const { Cell::new(0) };
}

/// The system's allocator, and what this thread holds of it.
struct Counting;

fn count(by: i64) {
    let _ = HELD.try_with(|h| h.set(h.get() + by));
}

// SAFETY: every call goes to the system's allocator as it is.
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        count(l.size() as i64);
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        count(-(l.size() as i64));
        unsafe { System.dealloc(p, l) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// Mode, path and content; of a submodule the content is the commit.
type Entry = (&'static str, Vec<u8>, String);

fn file(path: &str, text: &str) -> Entry {
    ("100644", path.into(), text.into())
}

fn link(path: &str) -> Entry {
    ("120000", path.into(), "elsewhere".into())
}

fn submodule(path: &str, commit: u64) -> Entry {
    ("160000", path.into(), format!("{commit:040x}"))
}

struct Repo {
    dir: PathBuf,
    entry: RepoEntry,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn git(dir: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = Command::new("git")
        .args(args)
        .env("GIT_DIR", dir.join("r.git"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("HOME", dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// A path as `git fast-import` reads it.
fn quoted(path: &[u8]) -> String {
    let octal = path.iter().map(|b| format!("\\{b:03o}"));
    format!("\"{}\"", octal.collect::<String>())
}

/// A repository with one ref for each of `trees`; the first is the default.
fn repo(name: &str, trees: &[Vec<Entry>]) -> Repo {
    let dir = std::env::temp_dir().join(format!("lf-ref-cache-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    git(&dir, &["init", "-q", "--bare"], b"");
    let mut stream = String::new();
    for (i, tree) in trees.iter().enumerate() {
        stream += &format!(
            "commit refs/heads/b{i:03}\ncommitter t <t@example.test> {i} +0000\ndata 0\ndeleteall\n"
        );
        for (mode, path, content) in tree {
            let path = quoted(path);
            stream += &match *mode {
                "160000" => format!("M 160000 {content} {path}\n"),
                _ => format!(
                    "M {mode} inline {path}\ndata {}\n{content}\n",
                    content.len()
                ),
            };
        }
    }
    git(&dir, &["fast-import", "--quiet"], stream.as_bytes());
    let format = "--format=%(refname) %(objectname) %(tree)";
    let refs: Vec<RefEntry> = git(&dir, &["for-each-ref", format], b"")
        .lines()
        .map(|l| {
            let mut it = l.split(' ').map(str::to_string);
            RefEntry {
                name: it.next().unwrap(),
                commit: it.next().unwrap(),
                root_tree: it.next().unwrap(),
            }
        })
        .collect();
    assert_eq!(refs.len(), trees.len());
    Repo {
        entry: RepoEntry {
            repo_id: "h/app".into(),
            host: "h".into(),
            clone_url: "https://h/o/app.git".into(),
            mirror_path: dir.join("r.git"),
            hash_algo: HashAlgo::Sha1,
            default_branch: "refs/heads/b000".into(),
            refs,
        },
        dir,
    }
}

fn assert_same(cached: &SnapshotResult, fresh: &SnapshotResult, what: &str) {
    assert_eq!(cached.snapshot, fresh.snapshot, "{what}");
    assert_eq!(cached.output, fresh.output, "{what}");
    assert!(cached.facts == fresh.facts, "{what}: facts");
    assert_eq!(cached.files_read, fresh.files_read, "{what}");
    assert_eq!(cached.bytes_read, fresh.bytes_read, "{what}");
}

/// The corpus of every ref, with a cache or without one.
fn corpus(repo: &Repo, cached: bool) -> Corpus {
    let owned = default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let manifest = Manifest {
        format_version: 1,
        tier: "t".into(),
        repos: vec![repo.entry.clone()],
    };
    let limits = Limits::DEFAULT;
    let mut cache = ExtractCache::default();
    let cache = cached.then_some(&mut cache);
    let mut c = extract_corpus_with(&manifest, &[], &parsers, &limits, cache, |_| {}).unwrap();
    if !cached {
        let refs = repo.entry.refs.iter();
        let all = refs.map(|r| extract_snapshot(&repo.entry, r, &parsers, &limits).unwrap());
        c.snapshots = all.collect();
    }
    c
}

/// Every row of every table of the graph of `corpus`.
fn graph(repo: &Repo, mut corpus: Corpus) -> Vec<String> {
    let path = repo.dir.join("g.db");
    let resolved = resolve::resolve(&mut corpus);
    let w = GraphWriter::create(&path).unwrap();
    w.finish(&corpus, &resolved, &[], None).unwrap();
    let conn = open_read_only(&path).unwrap();
    let mut tables = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
        .unwrap();
    let tables: Vec<String> = tables
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let mut out = Vec::new();
    for t in tables {
        let mut rows = conn.prepare(&format!("SELECT * FROM {t}")).unwrap();
        let columns = rows.column_count();
        let mut rows = rows.query([]).unwrap();
        while let Some(r) = rows.next().unwrap() {
            let row: Vec<String> = (0..columns)
                .map(|i| format!("{:?}", r.get_ref(i).unwrap()))
                .collect();
            out.push(format!("{t}: {}", row.join(" ")));
        }
    }
    out
}

/// What the corpus of `refs` refs holds, whose trees have the same `n`
/// entries and one of their own.
fn held(kind: &str, n: usize, refs: usize) -> i64 {
    let entry = |i: usize| match kind {
        "submodules" => submodule(&format!("m{}/s{i}", i % 9), 7),
        "manifests" => link(&format!("m{}/s{i}/package.json", i % 9)),
        _ => link(&format!("m{}/s{i}/yarn.lock", i % 9)),
    };
    let trees: Vec<Vec<Entry>> = (0..refs)
        .map(|r| (0..n).chain([n + r]).map(entry).collect())
        .collect();
    let repo = repo(&format!("held-{kind}-{refs}"), &trees);
    let before = HELD.get();
    let c = corpus(&repo, true);
    let after = HELD.get();
    // Nothing is left out for that.
    for s in &c.snapshots {
        let noted = s
            .output
            .diagnostics
            .iter()
            .filter(|d| matches!(d.code, DiagCode::UnpairedGitlink | DiagCode::Symlink));
        let locks = kind == "lockfiles";
        assert_eq!(noted.count(), if locks { 0 } else { n + 1 }, "{kind}");
    }
    let rows = graph(&repo, c);
    let table = match kind {
        "lockfiles" => "bf_lockfile: ",
        _ => "diagnostic: ",
    };
    let rows = rows.iter().filter(|r| r.starts_with(table)).count();
    assert_eq!(rows, (n + 1) * refs, "{kind}");
    after - before
}

/// One more ref costs what is new in it, however many submodules or links
/// its tree has in common with the others.
#[test]
fn what_the_refs_have_in_common_is_held_once() {
    for kind in ["submodules", "manifests", "lockfiles"] {
        let n = 1500;
        let (few, many) = (held(kind, n, 4), held(kind, n, 24));
        let each = (many - few) / 20;
        println!("{kind}: {few} and {many} bytes, {each} for each ref");
        // Less than ten bytes for each of the notes that are not new.
        assert!(each < 10 * n as i64, "{kind}: {each} bytes for each ref");
    }
}

/// Two refs that differ in one input of a parser group alone.
fn pairs() -> Vec<(&'static str, Vec<Entry>, Vec<Entry>)> {
    let go_mod = "module h/app\n\ngo 1.21\n\nrequire h/x v1.0.0\n";
    let sum = |v: &str| file("go.sum", &format!("h/x {v} h1:a=\nh/x {v}/go.mod h1:b=\n"));
    let npm = file("package.json", r#"{"name":"app","workspaces":["p/*"]}"#);
    let pom = "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version>\
        <dependencies><dependency><groupId>g</groupId><artifactId>x</artifactId>\
        <version>${v}</version></dependency></dependencies></project>";
    let modules = |url: &str| {
        let text = format!("[submodule \"x\"]\n\tpath = x\n\turl = {url}\n");
        file(".gitmodules", &text)
    };
    let member = [
        file(
            "m/Cargo.toml",
            "[package]\nname = \"m\"\nversion = \"1.0.0\"\n",
        ),
        file(
            "m/Cargo.lock",
            "version = 4\n\n[[package]]\nname = \"m\"\nversion = \"1.0.0\"\n",
        ),
    ];
    let large = |path: &str| file(path, &"#".repeat(300 * 1024));
    let with = |common: &[Entry], own: Entry| common.iter().cloned().chain([own]).collect();
    let go = [file("go.mod", go_mod)];
    let mvn = [file("pom.xml", pom)];
    let config = |v: &str| file(".mvn/maven.config", &format!("-Dv={v}\n"));
    let paired = [modules("../x.git")];
    let odd = file(
        ".gitmodules",
        "[submodule \"x\"]\n\tpath = x\u{FFFD}\n\turl = ../x.git\n",
    );
    let npm = [npm];
    vec![
        (
            "the content of go.sum",
            with(&go, sum("v1.0.0")),
            with(&go, sum("v1.1.0")),
        ),
        (
            "whether there is a go.sum",
            with(&go, sum("v1.0.0")),
            go.to_vec(),
        ),
        (
            "the content of maven.config",
            with(&mvn, config("1")),
            with(&mvn, config("2")),
        ),
        (
            "whether there is a maven.config",
            with(&mvn, config("1")),
            mvn.to_vec(),
        ),
        (
            "a manifest that is not read",
            member.to_vec(),
            with(&member, large("Cargo.toml")),
        ),
        (
            "the path of a manifest that is not read",
            with(&member, large("other/Cargo.toml")),
            with(&member, large("Cargo.toml")),
        ),
        (
            "the path of a submodule",
            with(&npm, submodule("q/x", 1)),
            with(&npm, submodule("p/x", 1)),
        ),
        (
            "the commit of a submodule",
            with(&paired, submodule("x", 1)),
            with(&paired, submodule("x", 2)),
        ),
        (
            "whether the path of a submodule is text",
            vec![odd.clone(), submodule("x\u{FFFD}", 1)],
            vec![odd, ("160000", b"x\xff".to_vec(), format!("{:040x}", 1))],
        ),
        (
            "the path of a link",
            with(&npm, link("q/x")),
            with(&npm, link("p/x")),
        ),
        (
            "the path of a file",
            vec![file("go.mod", go_mod)],
            vec![file("a/go.mod", go_mod)],
        ),
        (
            "the content of a file",
            vec![modules("../x.git")],
            vec![modules("../y.git"), submodule("x", 1)],
        ),
    ]
}

/// For each input that belongs to the key of a parser group: refs that
/// differ in it alone have different graphs, and the cached one is the fresh
/// one, whichever ref comes first.
#[test]
fn a_ref_that_differs_in_one_input_has_a_graph_of_its_own() {
    let owned = default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    for (i, (what, a, b)) in pairs().into_iter().enumerate() {
        for (turn, trees) in [[a.clone(), b.clone()], [b, a]].iter().enumerate() {
            let repo = repo(&format!("pair-{i}-{turn}"), trees);
            let mut cache = ExtractCache::default();
            let mut all = Vec::new();
            for r in &repo.entry.refs {
                let limits = &Limits::DEFAULT;
                let fresh = extract_snapshot(&repo.entry, r, &parsers, limits).unwrap();
                let cached =
                    extract_snapshot_cached(&repo.entry, r, &parsers, limits, &mut cache).unwrap();
                assert_same(&cached, &fresh, what);
                all.push(fresh);
            }
            let differ = all[0].output != all[1].output || all[0].facts != all[1].facts;
            assert!(differ, "{what}: this pair shows nothing");
            assert_eq!(
                graph(&repo, corpus(&repo, true)),
                graph(&repo, corpus(&repo, false)),
                "{what}"
            );
        }
    }
}

/// The clone URL, which relative URLs of submodules rest on, the limits and
/// the repository are inputs too.
#[test]
fn a_cache_does_not_mix_repositories_urls_or_limits() {
    let owned = default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let text = "[submodule \"x\"]\n\tpath = x\n\turl = ../x.git\n";
    let tree = vec![
        file(".gitmodules", text),
        submodule("x", 1),
        file(
            "package.json",
            r#"{"name":"a","dependencies":{"b":"1","c":"1"}}"#,
        ),
        file(
            "p/pom.xml",
            "<project><groupId>g</groupId><artifactId>a</artifactId><version>1</version></project>",
        ),
    ];
    let repo = repo("inputs", &[tree]);
    let mut moved = repo.entry.clone();
    moved.clone_url = "https://other/o/app.git".into();
    let mut other = repo.entry.clone();
    other.repo_id = "h/other".into();
    let few = Limits {
        max_facts_per_file: 2,
        ..Limits::DEFAULT
    };
    let flat = Limits {
        max_nesting: 1,
        ..Limits::DEFAULT
    };
    let mut cache = ExtractCache::default();
    let mut outputs = Vec::new();
    for (entry, limits, what) in [
        (&repo.entry, Limits::DEFAULT, "first"),
        (&other, Limits::DEFAULT, "another repository"),
        (&moved, Limits::DEFAULT, "another clone URL"),
        (&repo.entry, few, "fewer facts"),
        (&repo.entry, flat, "less nesting"),
        (&repo.entry, Limits::DEFAULT, "first again"),
    ] {
        let r = &entry.refs[0];
        let fresh = extract_snapshot(entry, r, &parsers, &limits).unwrap();
        let cached = extract_snapshot_cached(entry, r, &parsers, &limits, &mut cache).unwrap();
        assert_same(&cached, &fresh, what);
        outputs.push(fresh.output);
    }
    for other in [2, 3, 4] {
        assert!(outputs[0] != outputs[other], "{other}");
    }
}

/// Numbers that are the same in every run.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

/// One of the files, links and submodules that a random tree is made of.
/// Many have the same path, so that the refs replace them.
fn random_entry(r: &mut Numbers) -> Entry {
    let dir = ["", "p/a/", "p/b/", "p/", "q/", "m/x/"][r.below(6) as usize];
    let at = |name: &str| format!("{dir}{name}");
    let v = r.below(3);
    match r.below(23) {
        0 => file(
            &at("package.json"),
            &format!(
                r#"{{"name":"n{v}","version":"{v}.0.0","workspaces":["p/*"],"dependencies":{{"left":"^{v}.0.0"}}}}"#
            ),
        ),
        1 => file(
            &at("package-lock.json"),
            &format!(
                r#"{{"lockfileVersion":3,"packages":{{"":{{"dependencies":{{"left":"^{v}.0.0"}}}},"node_modules/left":{{"version":"{v}.1.0"}}}}}}"#
            ),
        ),
        2 => file(
            &at("go.mod"),
            &format!("module h/m{v}\n\ngo 1.21\n\nrequire h/x v1.{v}.0\n"),
        ),
        3 => file(
            &at("go.sum"),
            &format!("h/x v1.{v}.0 h1:a=\nh/x v1.{v}.0/go.mod h1:b=\n"),
        ),
        4 => file(
            &at("Cargo.toml"),
            &format!(
                "[package]\nname = \"c{v}\"\nversion = \"1.0.0\"\n\n[workspace]\nmembers = [\"p/*\"]\n\n[dependencies]\nleft = \"{v}\"\n"
            ),
        ),
        5 => file(
            &at("Cargo.lock"),
            &format!(
                "version = 4\n\n[[package]]\nname = \"c{v}\"\nversion = \"1.0.0\"\ndependencies = [\"left\"]\n\n[[package]]\nname = \"left\"\nversion = \"{v}.0.1\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
            ),
        ),
        6 => file(&at("Cargo.toml"), &"#".repeat(257 * 1024 + v as usize)),
        7 => file(
            &at("pyproject.toml"),
            &format!(
                "[project]\nname = \"y{v}\"\ndependencies = [\"left>={v}\"]\n\n[tool.uv.workspace]\nmembers = [\"p/*\"]\n"
            ),
        ),
        8 => file(
            &at("settings.gradle"),
            &format!("include ':p:a'\ninclude ':p{v}'\n"),
        ),
        9 => file(
            &at("build.gradle"),
            &format!("plugins {{ id 'java' }}\ndependencies {{ implementation 'g:left:{v}' }}\n"),
        ),
        10 => file(
            &at("pom.xml"),
            &format!(
                "<project><groupId>g</groupId><artifactId>a{v}</artifactId><version>1</version><dependencies><dependency><groupId>g</groupId><artifactId>left</artifactId><version>${{v}}</version></dependency></dependencies></project>"
            ),
        ),
        11 => file(".mvn/maven.config", &format!("-Dv={v}\n")),
        12 => file(
            &at("A.csproj"),
            &format!(
                "<Project Sdk=\"Microsoft.NET.Sdk\"><ItemGroup><PackageReference Include=\"Left\" Version=\"{v}\"/></ItemGroup></Project>"
            ),
        ),
        13 => file(
            ".gitmodules",
            &format!("[submodule \"x\"]\n\tpath = s/{v}\n\turl = ../x{v}.git\n"),
        ),
        14 => submodule(&format!("s/{}", r.below(40)), v),
        15 => submodule(&at(&format!("sub{v}")), v),
        16 => link(&at("package.json")),
        17 => link(&at("yarn.lock")),
        18 => link(&at(&format!("link{v}"))),
        19 => file(
            &at("build.gradle"),
            "plugins { id 'org.ex.own' }\ndependencies { implementation 'g:left:1' }\n",
        ),
        20 => {
            let below = ["", "/src", "/src/main/java"][r.below(3) as usize];
            let path = at(&format!("buildSrc{below}"));
            match v {
                0 => link(&path),
                _ => submodule(&path, v),
            }
        }
        21 => file(
            "p/a/settings.gradle",
            &format!("includeFlat 'b', 'sub{v}'\n"),
        ),
        _ => {
            let mode = ["100644", "120000", "160000"][v as usize];
            let mut path = at("").into_bytes();
            path.extend([0xff, b'0' + r.below(3) as u8]);
            path.extend_from_slice(b"/package.json");
            let content = match mode {
                "160000" => format!("{:040x}", 5),
                _ => "{}".into(),
            };
            (mode, path, content)
        }
    }
}

/// Add `e` to a tree in the place of what is at its path, above or below it.
fn put(tree: &mut Vec<Entry>, e: Entry) {
    let is_in = |a: &[u8], b: &[u8]| a == b || (a.starts_with(b) && a.get(b.len()) == Some(&b'/'));
    tree.retain(|t| !is_in(&t.1, &e.1) && !is_in(&e.1, &t.1));
    tree.push(e);
}

/// Over random repositories the graph of a build with the cache is that of
/// one without it, row for row.
#[test]
fn a_cached_graph_equals_a_fresh_one_on_random_repositories() {
    // More by hand: `LF_SEEDS=200`.
    let seeds = std::env::var("LF_SEEDS").ok().and_then(|s| s.parse().ok());
    for seed in 1..=seeds.unwrap_or(4) {
        let mut r = Numbers(0x9e37_79b9_7f4a_7c15 ^ seed);
        let mut tree: Vec<Entry> = Vec::new();
        for i in 0..150 {
            put(&mut tree, submodule(&format!("many/{i}"), 3));
        }
        for _ in 0..25 {
            put(&mut tree, random_entry(&mut r));
        }
        let mut trees = vec![tree.clone()];
        for _ in 0..40 {
            // Some refs have the tree of the one before.
            for _ in 0..r.below(3) {
                put(&mut tree, random_entry(&mut r));
                let gone = r.below(tree.len() as u64) as usize;
                tree.remove(gone);
            }
            trees.push(tree.clone());
        }
        let repo = repo(&format!("random-{seed}"), &trees);
        let (cached, fresh) = (corpus(&repo, true), corpus(&repo, false));
        for (c, f) in cached.snapshots.iter().zip(&fresh.snapshots) {
            assert_same(c, f, &format!("seed {seed}"));
            // Rows are in the order of their paths, so which of the two lists
            // is written first matters only for a path that is in both.
            let read: HashSet<&str> = c.output.locks.iter().map(|l| &l.path[..]).collect();
            let both = c
                .output
                .unread_locks
                .iter()
                .find(|l| read.contains(&l.path[..]));
            assert!(both.is_none(), "seed {seed}: {both:?}");
        }
        let rows = graph(&repo, cached);
        assert!(rows.len() > 1000, "{}", rows.len());
        assert!(rows == graph(&repo, fresh), "seed {seed}");
    }
}
