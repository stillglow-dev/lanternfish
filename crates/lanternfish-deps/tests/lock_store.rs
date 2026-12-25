//! Lockfile graphs on their way into the database: which lockfiles of a
//! snapshot are read, what is said of the others, and that a content is
//! stored once although every snapshot answers for itself.
//!
//! In most tests the reader is a stub: [`Stub`] turns a small JSON text into
//! a graph. It runs beside the real npm parser, so the rows that existed
//! before the lock tables are there as well. The tests that say so use the
//! real readers. No network; git runs only through `lanternfish_core::git`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};

use lanternfish_core::git::{git_cmd, hardened_git};
use lanternfish_core::{HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_deps::facts::locks::{
    EdgeKind, EntrySource, LockCaps, LockContent, LockDraft, LockEdge, LockEntry, LockFormat,
    LockLoose, LockModule, LockOccurrence, LockStart, StartKind, StartsState,
};
use lanternfish_deps::facts::store::has_lock_facts;
use lanternfish_deps::js::JsParser;
use lanternfish_deps::parser::detect_by_basename;
use lanternfish_deps::store::{GraphWriter, open_read_only};
use lanternfish_deps::{
    Corpus, Ecosystem, EcosystemParser, ExtractCache, ExtractOptions, FileKind, FileRequest,
    Limits, ModuleIdx, NeverIndexContent, ParseInput, ParseOutput, ParserGroup, default_parsers,
    extract_corpus_into, resolve, store,
};
use rusqlite::Connection;

const REPO: &str = "example.test/app";

/// Reads `package-lock.json`: `packages` are the entries, `edges` the
/// `[child, parent]` pairs, `loose` a number of loose rows. The module in
/// the lockfile's folder starts at entry 0.
#[derive(Debug, Default)]
struct Stub {
    /// Name every reading differently, as a reader that looks at more than
    /// the bytes would.
    impure: Option<AtomicU32>,
    /// Report another blob than the one that was given.
    wrong_blob: bool,
    /// Be the Cargo group and read `Cargo.lock`, in the same JSON.
    cargo: bool,
    /// Delete this file when asked which paths to read: after the tree was
    /// listed and before a blob is read.
    vanish: Option<PathBuf>,
}

impl EcosystemParser for Stub {
    fn group(&self) -> ParserGroup {
        if self.cargo {
            ParserGroup::GoCargo
        } else {
            ParserGroup::Js
        }
    }

    fn ecosystems(&self) -> &'static [Ecosystem] {
        JsParser.ecosystems()
    }

    fn detect(&self, paths: &[&str]) -> Vec<FileRequest> {
        if let Some(object) = &self.vanish {
            std::fs::remove_file(object).unwrap();
        }
        if self.cargo {
            detect_by_basename(paths, |b| (b == "Cargo.lock").then_some(FileKind::Lockfile))
        } else {
            JsParser.detect(paths)
        }
    }

    fn parse(&self, input: &ParseInput<'_>) -> ParseOutput {
        let (mut out, name, format) = if self.cargo {
            (ParseOutput::default(), "Cargo.lock", LockFormat::Cargo)
        } else {
            (JsParser.parse(input), "package-lock.json", LockFormat::Npm)
        };
        // The stub answers for the lockfiles, not the real reader.
        out.locks.clear();
        for f in input.files {
            let Some(dir) = f.path.strip_suffix(name) else {
                continue;
            };
            let v: serde_json::Value = serde_json::from_slice(&f.bytes).unwrap();
            let mut d = LockDraft::new(format, Some("3".into()));
            for (n, (key, p)) in v["packages"].as_object().unwrap().iter().enumerate() {
                let mut name = key.rsplit("node_modules/").next().unwrap().to_string();
                if let Some(c) = &self.impure {
                    name = format!("{name}{}", c.fetch_add(1, Ordering::Relaxed));
                }
                d.entries.push(LockEntry {
                    name,
                    version: p["version"].as_str().unwrap_or("").into(),
                    source: if key.is_empty() {
                        EntrySource::Local
                    } else {
                        EntrySource::Registry
                    },
                    flags: Some(0),
                    line: Some(n as u32 + 1),
                });
            }
            for e in v["edges"].as_array().into_iter().flatten() {
                d.edges.push(LockEdge {
                    child: e[0].as_u64().unwrap() as u32,
                    parent: e[1].as_u64().unwrap() as u32,
                    kind: EdgeKind::Peer,
                    one_of: true,
                });
            }
            let blob = if self.wrong_blob {
                "0".repeat(40)
            } else {
                f.blob_oid.clone()
            };
            let mut l =
                LockOccurrence::read(f.path.clone(), blob, d.read_to_end(&LockCaps::DEFAULT));
            l.loose = (0..v["loose"].as_u64().unwrap_or(0) as u32)
                .map(|entry| LockLoose { entry, group: 7 })
                .collect();
            let manifest = format!("{dir}package.json");
            if let Some(i) = out.modules.iter().position(|m| m.manifest_path == manifest) {
                l.modules.push(LockModule {
                    module: ModuleIdx(i as u32),
                    state: StartsState::Read,
                    starts: vec![LockStart {
                        entry: 0,
                        kind: StartKind::Own,
                    }],
                });
            }
            out.locks.push(l);
        }
        out
    }
}

fn git(dir: &Path, args: &[&str], input: &[u8]) -> String {
    let mut cmd = git_cmd(dir);
    cmd.args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.test")
        .env("GIT_AUTHOR_DATE", "@0 +0000")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.test")
        .env("GIT_COMMITTER_DATE", "@0 +0000")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// One repository on disk, removed at the end.
struct Repo {
    root: PathBuf,
    refs: Vec<RefEntry>,
}

impl Drop for Repo {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Repo {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("lf-lockstore-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut init = hardened_git();
        init.args(["init", "-q", "--bare"])
            .arg(root.join("app.git"));
        assert!(init.status().unwrap().success());
        Repo {
            root,
            refs: Vec::new(),
        }
    }

    /// Pin a ref whose tree holds these files.
    fn pin(&mut self, name: &str, files: &[(&str, &str)]) {
        let entries: Vec<_> = files
            .iter()
            .map(|(path, text)| ("100644", path.as_bytes(), *text))
            .collect();
        self.pin_entries(name, &entries);
    }

    /// [`Repo::pin`] with the mode of each entry and any bytes as its path.
    fn pin_entries(&mut self, name: &str, files: &[(&str, &[u8], &str)]) {
        let dir = self.root.join("app.git");
        let index = self.root.join("index");
        let _ = std::fs::remove_file(&index);
        let mut info = Vec::new();
        for (mode, path, text) in files {
            let oid = git(&dir, &["hash-object", "-w", "--stdin"], text.as_bytes());
            info.extend_from_slice(format!("{mode} {oid}\t").as_bytes());
            info.extend_from_slice(path);
            info.push(b'\n');
        }
        let run = |args: &[&str], input: &[u8]| {
            let mut cmd = git_cmd(&dir);
            cmd.args(args)
                .env("GIT_INDEX_FILE", &index)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped());
            let mut child = cmd.spawn().unwrap();
            child.stdin.take().unwrap().write_all(input).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(out.status.success(), "git {args:?}");
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        run(&["update-index", "--add", "--index-info"], &info);
        let tree = run(&["write-tree"], b"");
        let commit = git(&dir, &["commit-tree", &tree, "-m", name], b"");
        self.refs.push(RefEntry {
            name: name.into(),
            commit,
            root_tree: tree,
        });
    }

    fn manifest(&self) -> Manifest {
        Manifest {
            format_version: 1,
            tier: "t".into(),
            repos: vec![RepoEntry {
                repo_id: REPO.into(),
                host: "example.test".into(),
                clone_url: format!("https://{REPO}"),
                mirror_path: self.root.join("app.git"),
                hash_algo: HashAlgo::Sha1,
                default_branch: self.refs[0].name.clone(),
                refs: self.refs.clone(),
            }],
        }
    }

    fn extract(
        &self,
        parsers: &[&dyn EcosystemParser],
        opts: &ExtractOptions,
        w: &mut GraphWriter,
    ) -> anyhow::Result<Corpus> {
        // Every snapshot also from scratch, which must give the same.
        let mut cache = ExtractCache::default();
        cache.verify_every = 1;
        extract_corpus_into(
            &self.manifest(),
            &[],
            parsers,
            opts,
            Some(&mut cache),
            Some(&mut w.locks()),
            |_| {},
        )
    }

    fn build(&self, parsers: &[&dyn EcosystemParser], opts: &ExtractOptions) -> Connection {
        let path = self.root.join("g.db");
        let mut w = GraphWriter::create(&path).unwrap();
        let mut corpus = self.extract(parsers, opts, &mut w).unwrap();
        let resolved = resolve::resolve(&mut corpus);
        w.finish(&corpus, &resolved, &[], None).unwrap();
        open_read_only(&path).unwrap()
    }
}

/// Rows of `sql`, columns joined by a space, NULL as `-`.
fn rows(conn: &Connection, sql: &str) -> Vec<String> {
    let mut st = conn.prepare(sql).unwrap();
    let n = st.column_count();
    st.query_map([], |r| {
        let cols: Vec<String> = (0..n)
            .map(|i| match r.get_ref(i).unwrap() {
                rusqlite::types::ValueRef::Null => "-".into(),
                rusqlite::types::ValueRef::Integer(v) => v.to_string(),
                v => v.as_str().unwrap().to_string(),
            })
            .collect();
        Ok(cols.join(" "))
    })
    .unwrap()
    .collect::<rusqlite::Result<_>>()
    .unwrap()
}

fn n(conn: &Connection, table: &str) -> i64 {
    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

/// Ref, path, whether it has content, entry state and reason, edge state
/// and reason of every occurrence.
fn occurrences(conn: &Connection) -> Vec<String> {
    rows(
        conn,
        "SELECT s.ref_name, l.path, l.lock_id IS NOT NULL, l.entries_state, l.entries_reason,
                l.edges_state, l.edges_reason
           FROM bf_lockfile l JOIN snapshot s ON s.id = l.snapshot_id
          ORDER BY s.ref_name, l.path",
    )
}

const PKG: &str = r#"{"name": "app", "dependencies": {"left-pad": "^1.0.0"}}"#;

const LOCK: &str = r#"{
  "lockfileVersion": 3,
  "packages": {
    "": {"name": "app", "dependencies": {"left-pad": "^1.0.0"}},
    "node_modules/left-pad": {"version": "1.3.0"},
    "node_modules/only-indirect": {"version": "2.0.0"}
  },
  "edges": [[1, 0], [2, 1], [1, 2]]
}"#;

fn opts() -> ExtractOptions {
    ExtractOptions::default()
}

fn never(globs: &[&str]) -> ExtractOptions {
    ExtractOptions {
        never_index_content: NeverIndexContent::new(globs.iter().map(|g| g.to_string()).collect())
            .unwrap(),
        ..opts()
    }
}

/// The content is shared and the state is not: a snapshot that had no room
/// for the file says so, although another snapshot read the same blob.
#[test]
fn one_content_two_refs_and_one_of_them_has_no_room_for_it() {
    let bulky = format!("{PKG}{}", " ".repeat(2000));
    for order in [
        ["refs/heads/a", "refs/heads/b"],
        ["refs/heads/b", "refs/heads/a"],
    ] {
        let mut repo = Repo::new("budget");
        for r in order {
            let pkg = if r == "refs/heads/a" { PKG } else { &bulky };
            repo.pin(r, &[("package.json", pkg), ("package-lock.json", LOCK)]);
        }
        // Manifests go first: the bulky one leaves no room for the lockfile.
        let o = ExtractOptions {
            limits: Limits {
                max_snapshot_bytes: bulky.len() as u64 + 10,
                ..Limits::DEFAULT
            },
            ..opts()
        };
        let conn = repo.build(&[&Stub::default()], &o);
        assert_eq!(n(&conn, "bf_lock"), 1);
        assert_eq!(n(&conn, "bf_lock_entry"), 3);
        assert_eq!(
            occurrences(&conn),
            [
                "refs/heads/a package-lock.json 1 read - read -",
                "refs/heads/b package-lock.json 0 not_read snapshot_budget not_read \
                 snapshot_budget",
            ]
        );
    }
}

#[test]
fn an_excluded_lockfile_leaves_nothing_but_its_occurrence() {
    let mut repo = Repo::new("excluded");
    repo.pin(
        "refs/heads/main",
        &[
            ("package.json", PKG),
            ("package-lock.json", LOCK),
            ("web/package.json", PKG),
            ("web/package-lock.json", LOCK),
        ],
    );
    let locked = "SELECT path FROM dependency WHERE locked_version IS NOT NULL ORDER BY path";
    let conn = repo.build(&[&Stub::default()], &opts());
    let both = rows(&conn, locked);
    assert!(both.contains(&"package-lock.json".to_string()), "{both:?}");

    // One path of the two that hold the blob: the other is still read.
    let conn = repo.build(&[&Stub::default()], &never(&["web/**"]));
    assert_eq!(
        occurrences(&conn),
        [
            "refs/heads/main package-lock.json 1 read - read -",
            "refs/heads/main web/package-lock.json 0 not_read excluded_by_config not_read \
             excluded_by_config",
        ]
    );
    assert!(!rows(&conn, locked).iter().any(|p| p.starts_with("web/")));

    let conn = repo.build(&[&Stub::default()], &never(&["**/package-lock.json"]));
    for t in [
        "bf_lock",
        "bf_lock_entry",
        "bf_lock_edge",
        "bf_lock_module",
        "bf_lock_root",
        "bf_lock_loose",
    ] {
        assert_eq!(n(&conn, t), 0, "{t}");
    }
    assert_eq!(n(&conn, "bf_lockfile"), 2);
    assert_eq!(rows(&conn, locked), Vec::<String>::new());
    // The declarations are still there, and the warning says what is not.
    assert_eq!(
        rows(&conn, "SELECT path, name FROM dependency ORDER BY path"),
        ["package.json left-pad", "web/package.json left-pad"]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT path, severity, code FROM diagnostic ORDER BY path"
        ),
        [
            "package-lock.json warn excluded-by-config",
            "web/package-lock.json warn excluded-by-config"
        ]
    );
    drop(conn);
    let db = std::fs::read(repo.root.join("g.db")).unwrap();
    let has = |s: &str| db.windows(s.len()).any(|w| w == s.as_bytes());
    assert!(has("left-pad"));
    assert!(!has("only-indirect"));
}

/// Lockfiles of every ecosystem are left out, `go.sum` included, which no
/// parser asks for. Manifests are read.
#[test]
fn exclusion_covers_every_ecosystem_and_no_manifest() {
    let mut repo = Repo::new("ecosystems");
    repo.pin(
        "refs/heads/main",
        &[
            ("Cargo.lock", "version = 4\n"),
            (
                "Cargo.toml",
                "[package]\nname = \"c\"\nversion = \"1.0.0\"\n",
            ),
            ("go.mod", "module example.test/m\n"),
            ("go.sum", "example.test/x v1.0.0 h1:x=\n"),
            ("gradle.lockfile", "empty=\n"),
            ("poetry.lock", ""),
            ("bun.lock", "{}"),
        ],
    );
    let owned = default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let conn = repo.build(&parsers, &never(&["**"]));
    assert_eq!(
        rows(
            &conn,
            "SELECT path FROM diagnostic WHERE code = 'excluded-by-config' ORDER BY path"
        ),
        [
            "Cargo.lock",
            "bun.lock",
            "go.sum",
            "gradle.lockfile",
            "poetry.lock"
        ]
    );
    assert_eq!(
        occurrences(&conn),
        [
            "refs/heads/main Cargo.lock 0 not_read excluded_by_config not_read excluded_by_config",
            "refs/heads/main bun.lock 0 not_read excluded_by_config not_read excluded_by_config",
        ]
    );
    assert_eq!(
        rows(&conn, "SELECT manifest_path FROM module ORDER BY 1"),
        ["Cargo.toml", "go.mod"]
    );
}

#[test]
fn every_lockfile_that_is_not_read_says_why() {
    let mut repo = Repo::new("reasons");
    let big = format!("{LOCK}{}", " ".repeat(5000));
    repo.pin(
        "refs/heads/main",
        &[
            ("a/package-lock.json", LOCK),
            ("b/bun.lock", "{}"),
            ("b/bun.lockb", "x"),
            ("c/pnpm-lock.feature.yaml", "lockfileVersion: '9.0'\n"),
            ("c/pnpm-lock..yaml", ""),
            ("c/pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
            ("d/package-lock.json", &big),
            ("e/npm-shrinkwrap.json", "{}"),
            ("f/Cargo.lock", "version = 4\n"),
            ("node_modules/x/yarn.lock", ""),
        ],
    );
    let o = ExtractOptions {
        limits: Limits {
            max_lockfile_bytes: 4000,
            ..Limits::DEFAULT
        },
        ..opts()
    };
    let conn = repo.build(&[&Stub::default()], &o);
    assert_eq!(
        rows(
            &conn,
            "SELECT path, format, lock_id IS NOT NULL, entries_state, entries_reason
               FROM bf_lockfile ORDER BY path"
        ),
        [
            "a/package-lock.json npm 1 read -",
            "b/bun.lock bun 0 not_read format_not_parsed",
            "b/bun.lockb bun 0 not_read format_not_parsed",
            "c/pnpm-lock.feature.yaml pnpm 0 not_read branch_lockfile",
            "c/pnpm-lock.yaml pnpm 0 not_read format_not_parsed",
            "d/package-lock.json npm 0 not_read size_cap",
            "e/npm-shrinkwrap.json npm 0 not_read format_not_parsed",
            "f/Cargo.lock cargo 0 not_read format_not_parsed",
            "node_modules/x/yarn.lock yarn 0 not_read format_not_parsed",
        ]
    );
    // The cap on the number of files is a budget of the snapshot too.
    let o = ExtractOptions {
        limits: Limits {
            max_files_per_snapshot: 1,
            ..Limits::DEFAULT
        },
        ..opts()
    };
    let conn = repo.build(&[&Stub::default()], &o);
    assert_eq!(
        rows(
            &conn,
            "SELECT path, entries_reason FROM bf_lockfile
              WHERE path IN ('a/package-lock.json', 'd/package-lock.json') ORDER BY path"
        ),
        [
            "a/package-lock.json -",
            "d/package-lock.json snapshot_budget"
        ]
    );
}

/// A link is not followed, and a path that is not UTF-8 is not opened. Both
/// have their row, which holds nothing of where the link leads.
#[test]
fn a_link_and_a_path_that_is_not_utf8_are_disclosed() {
    let mut repo = Repo::new("odd");
    repo.pin_entries(
        "refs/heads/main",
        &[
            ("100644", b"package-lock.json", LOCK),
            (
                "120000",
                b"npm-shrinkwrap.json",
                "../elsewhere/secret-target",
            ),
            ("120000", b"web/package-lock.json", "../package-lock.json"),
            ("120000", b"web/bun.lock", "secret-target"),
            ("120000", b"web/README", "secret-target"),
            ("120000", b"l\xff/yarn.lock", "secret-target"),
            ("100644", b"x\xfe/package-lock.json", LOCK),
            ("100644", b"x\xff/package-lock.json", LOCK),
            ("100644", b"x\xff/README", ""),
            ("100644", b"q\"\\\xff/Cargo.lock", ""),
            ("100644", b"pnpm-lock.\xff.yaml", ""),
        ],
    );
    let sql = "SELECT path, format, lock_id IS NOT NULL, entries_state, entries_reason,
                      edges_state, edges_reason
                 FROM bf_lockfile ORDER BY path";
    let conn = repo.build(&[&Stub::default()], &opts());
    assert_eq!(
        rows(&conn, sql),
        [
            r#""l\377/yarn.lock" yarn 0 not_read symlink not_read symlink"#,
            r#""pnpm-lock.\377.yaml" pnpm 0 not_read not_utf8 not_read not_utf8"#,
            r#""q\"\\\377/Cargo.lock" cargo 0 not_read not_utf8 not_read not_utf8"#,
            r#""x\376/package-lock.json" npm 0 not_read not_utf8 not_read not_utf8"#,
            r#""x\377/package-lock.json" npm 0 not_read not_utf8 not_read not_utf8"#,
            "npm-shrinkwrap.json npm 0 not_read symlink not_read symlink",
            "package-lock.json npm 1 read - read -",
            "web/bun.lock bun 0 not_read symlink not_read symlink",
            "web/package-lock.json npm 0 not_read symlink not_read symlink",
        ]
    );
    // The tools that answer today read the diagnostics. The only one is about
    // the regular lockfile, which has no package.json beside it.
    assert_eq!(
        rows(&conn, "SELECT DISTINCT path FROM diagnostic"),
        ["package-lock.json"]
    );
    drop(conn);
    let db = std::fs::read(repo.root.join("g.db")).unwrap();
    let target = b"secret-target";
    assert!(!db.windows(target.len()).any(|w| w == target));

    // An excluded link says so. No glob matches a path that is not UTF-8.
    let conn = repo.build(&[&Stub::default()], &never(&["**"]));
    assert_eq!(
        rows(
            &conn,
            "SELECT path, entries_reason FROM bf_lockfile ORDER BY path"
        ),
        [
            r#""l\377/yarn.lock" symlink"#,
            r#""pnpm-lock.\377.yaml" not_utf8"#,
            r#""q\"\\\377/Cargo.lock" not_utf8"#,
            r#""x\376/package-lock.json" not_utf8"#,
            r#""x\377/package-lock.json" not_utf8"#,
            "npm-shrinkwrap.json excluded_by_config",
            "package-lock.json excluded_by_config",
            "web/bun.lock excluded_by_config",
            "web/package-lock.json excluded_by_config",
        ]
    );
}

/// A blob that is in the listing and gone when it is read.
#[test]
fn a_lockfile_whose_blob_is_gone_is_disclosed() {
    let mut repo = Repo::new("gone");
    repo.pin(
        "refs/heads/main",
        &[("package.json", PKG), ("package-lock.json", LOCK)],
    );
    let dir = repo.root.join("app.git");
    let oid = git(&dir, &["hash-object", "--stdin"], LOCK.as_bytes());
    let stub = Stub {
        vanish: Some(dir.join("objects").join(&oid[..2]).join(&oid[2..])),
        ..Stub::default()
    };
    let path = repo.root.join("g.db");
    let mut w = GraphWriter::create(&path).unwrap();
    // No cache: it would list the tree again, and git refuses to.
    let mut corpus = extract_corpus_into(
        &repo.manifest(),
        &[],
        &[&stub],
        &opts(),
        None,
        Some(&mut w.locks()),
        |_| {},
    )
    .unwrap();
    let resolved = resolve::resolve(&mut corpus);
    w.finish(&corpus, &resolved, &[], None).unwrap();
    let conn = open_read_only(&path).unwrap();
    assert_eq!(
        occurrences(&conn),
        ["refs/heads/main package-lock.json 0 not_read missing_blob not_read missing_blob"]
    );
    assert_eq!(
        rows(&conn, "SELECT path, severity, code FROM diagnostic"),
        ["package-lock.json warn missing-blob"]
    );
}

/// The real parsers, as every build uses them.
fn build_with_real_readers(repo: &Repo, opts: &ExtractOptions) -> Connection {
    let owned = default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    repo.build(&parsers, opts)
}

/// Manifest, lockfile, state and reason of every module with a lockfile.
fn modules(conn: &Connection) -> Vec<String> {
    rows(
        conn,
        "SELECT m.manifest_path, f.path, l.roots_state, l.reason
           FROM bf_lock_module l JOIN module m ON m.id = l.module_id
           JOIN bf_lockfile f ON f.id = l.lockfile_id
          ORDER BY m.manifest_path",
    )
}

/// A `Cargo.toml` that no parser is given, because it is too large or a
/// link, can be the workspace of the packages below it.
#[test]
fn a_manifest_that_is_not_read_leaves_those_below_it_not_compared() {
    let member = "[package]\nname = \"m\"\nversion = \"0.1.0\"\n";
    let lock = "version = 4\n\n[[package]]\nname = \"m\"\nversion = \"0.1.0\"\n";
    let ws = "[workspace]\nmembers = [\"m\"]\n";
    let large = format!("{ws}#{}\n", "x".repeat(256 * 1024));
    let mut repo = Repo::new("unreadmanifest");
    for (name, mode, root) in [
        ("refs/heads/a-read", "100644", ws),
        ("refs/heads/b-large", "100644", &large),
        ("refs/heads/c-link", "120000", "other.toml"),
    ] {
        repo.pin_entries(
            name,
            &[
                (mode, b"Cargo.toml", root),
                ("100644", b"Cargo.lock", lock),
                ("100644", b"m/Cargo.toml", member),
            ],
        );
    }
    // The same files are given to the parser as with the large one.
    repo.pin(
        "refs/heads/d-gone",
        &[("Cargo.lock", lock), ("m/Cargo.toml", member)],
    );
    // And here, where the one that is not read is beside the package.
    repo.pin_entries(
        "refs/heads/e-beside",
        &[
            ("120000", b"n/Cargo.toml", "other.toml"),
            ("100644", b"Cargo.lock", lock),
            ("100644", b"m/Cargo.toml", member),
        ],
    );
    let conn = build_with_real_readers(&repo, &opts());
    let of_m: Vec<String> = rows(
        &conn,
        "SELECT s.ref_name, f.path, l.roots_state, l.reason
           FROM bf_lock_module l JOIN module m ON m.id = l.module_id
           JOIN bf_lockfile f ON f.id = l.lockfile_id
           JOIN snapshot s ON s.id = f.snapshot_id
          WHERE m.manifest_path = 'm/Cargo.toml' ORDER BY s.ref_name",
    );
    assert_eq!(
        of_m,
        [
            "refs/heads/a-read Cargo.lock read -",
            "refs/heads/b-large Cargo.lock partial declaration_not_compared",
            "refs/heads/c-link Cargo.lock partial declaration_not_compared",
        ]
    );
}

/// The real parsers: a lockfile without a reader does not pass for read, and
/// one beside it that has a reader is.
#[test]
fn a_lockfile_without_a_reader_is_not_read() {
    let mut repo = Repo::new("noreader");
    repo.pin(
        "refs/heads/main",
        &[
            ("npm/package.json", PKG),
            ("npm/package-lock.json", LOCK),
            ("pnpm/package.json", PKG),
            ("pnpm/pnpm-lock.yaml", "lockfileVersion: '9.0'\n"),
            ("yarn/package.json", PKG),
            ("yarn/yarn.lock", "# yarn lockfile v1\n"),
        ],
    );
    let conn = build_with_real_readers(&repo, &opts());
    assert_eq!(
        occurrences(&conn),
        [
            "refs/heads/main npm/package-lock.json 1 read - read -",
            "refs/heads/main pnpm/pnpm-lock.yaml 0 not_read format_not_parsed not_read \
             format_not_parsed",
            "refs/heads/main yarn/yarn.lock 0 not_read format_not_parsed not_read \
             format_not_parsed",
        ]
    );
    assert_eq!(n(&conn, "bf_lock"), 1);
    assert!(has_lock_facts(&conn));
}

/// What npm writes for [`PKG`], with an address that holds a credential.
const REAL_NPM: &str = r#"{
  "name": "app",
  "lockfileVersion": 3,
  "requires": true,
  "packages": {
    "": {"name": "app", "dependencies": {"left-pad": "^1.0.0"}},
    "node_modules/left-pad": {
      "version": "1.3.0",
      "resolved": "https://user:planted-secret@npm.example.test/left-pad/-/left-pad-1.3.0.tgz",
      "dependencies": {"only-indirect": "^2.0.0"}
    },
    "node_modules/only-indirect": {"version": "2.0.0", "dev": true}
  }
}
"#;

/// The real readers' graphs and joins, npm and Cargo in one snapshot, row by
/// row.
#[test]
fn what_the_real_readers_read_is_stored() {
    let mut repo = Repo::new("realreaders");
    repo.pin(
        "refs/heads/main",
        &[
            ("web/package.json", PKG),
            ("web/package-lock.json", REAL_NPM),
            (
                "Cargo.toml",
                "[package]\nname = \"tool\"\nversion = \"0.1.0\"\n[dependencies]\na = \"1\"\n\
                 [patch.crates-io]\nb = { git = \"https://user:planted-secret@host.example.test/b\" }\n",
            ),
            (
                "Cargo.lock",
                "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"1.2.0\"\n\
                 source = \"registry+https://github.com/rust-lang/crates.io-index\"\n\
                 dependencies = [\n \"b\",\n]\n\n\
                 [[package]]\nname = \"b\"\nversion = \"3.0.0\"\n\
                 source = \"git+https://user:planted-secret@host.example.test/b#0123\"\n\n\
                 [[package]]\nname = \"tool\"\nversion = \"0.1.0\"\n\
                 dependencies = [\n \"a\",\n]\n",
            ),
        ],
    );
    let conn = build_with_real_readers(&repo, &opts());
    assert_eq!(
        occurrences(&conn),
        [
            "refs/heads/main Cargo.lock 1 read - read -",
            "refs/heads/main web/package-lock.json 1 read - read -",
        ]
    );
    let entry = "l.format, e.n, e.name, e.version, e.src";
    assert_eq!(
        rows(
            &conn,
            &format!(
                "SELECT {entry} FROM bf_lock_entry e JOIN bf_lock l ON l.id = e.lock_id
                  ORDER BY l.format, e.n"
            )
        ),
        [
            "cargo 0 a 1.2.0 -",
            "cargo 1 b 3.0.0 2",
            "cargo 2 tool 0.1.0 1",
            "npm 0 app  1",
            "npm 1 left-pad 1.3.0 -",
            "npm 2 only-indirect 2.0.0 -",
        ]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT l.format, e.child, e.parent, e.kind FROM bf_lock_edge e
               JOIN bf_lock l ON l.id = e.lock_id ORDER BY l.format, e.child"
        ),
        ["cargo 0 2 4", "cargo 1 0 4", "npm 1 0 0", "npm 2 1 0"]
    );
    assert_eq!(
        modules(&conn),
        [
            "Cargo.toml Cargo.lock partial features_not_recorded",
            // Its address is not in the registry of npm.
            "web/package.json web/package-lock.json partial depends_on_npm_version",
        ]
    );
    // Each starts at its own entry.
    assert_eq!(
        rows(
            &conn,
            "SELECT m.manifest_path, r.entry, r.kind FROM bf_lock_root r
               JOIN module m ON m.id = r.module_id ORDER BY m.manifest_path"
        ),
        ["Cargo.toml 2 5", "web/package.json 0 5"]
    );
    drop(conn);
    let db = std::fs::read(repo.root.join("g.db")).unwrap();
    let secret = b"planted-secret";
    assert!(!db.windows(secret.len()).any(|w| w == secret));
}

/// The real reader: a content is stored once under both of npm's file names,
/// and each module is judged by its own manifest.
#[test]
fn one_content_under_two_names_beside_different_manifests() {
    let more = r#"{"name": "app", "dependencies": {"left-pad": "^1.0.0", "added": "^1.0.0"}}"#;
    let mut repo = Repo::new("twonames");
    repo.pin(
        "refs/heads/main",
        &[
            ("a/package.json", PKG),
            ("a/package-lock.json", REAL_NPM),
            ("a/.npmrc", "registry=https://npm.example.test/\n"),
            ("b/package.json", more),
            ("b/npm-shrinkwrap.json", REAL_NPM),
        ],
    );
    let conn = build_with_real_readers(&repo, &opts());
    assert_eq!(n(&conn, "bf_lock"), 1);
    assert_eq!(n(&conn, "bf_lock_entry"), 3);
    assert_eq!(
        occurrences(&conn),
        [
            "refs/heads/main a/package-lock.json 1 read - read -",
            "refs/heads/main b/npm-shrinkwrap.json 1 read - read -",
        ]
    );
    assert_eq!(
        modules(&conn),
        [
            "a/package.json a/package-lock.json read -",
            "b/package.json b/npm-shrinkwrap.json partial stale_lockfile",
        ]
    );
}

#[test]
fn a_graph_is_stored_as_the_reader_gave_it() {
    let mut repo = Repo::new("rows");
    let lock = LOCK.replace("\"edges\"", "\"loose\": 2, \"edges\"");
    // A module of another folder first, so that positions and ids differ.
    repo.pin(
        "refs/heads/main",
        &[
            ("a/package.json", PKG),
            ("b/package.json", PKG),
            ("b/package-lock.json", &lock),
        ],
    );
    let conn = repo.build(&[&Stub::default()], &opts());
    assert_eq!(
        rows(
            &conn,
            "SELECT format, format_version, entries_state, edges_state, entries_reason,
                    edges_reason, skipped, dangling FROM bf_lock"
        ),
        ["npm 3 read read - - 0 0"]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT n, name, version, src, flags, line FROM bf_lock_entry ORDER BY n"
        ),
        [
            "0   1 0 1",
            "1 left-pad 1.3.0 - 0 2",
            "2 only-indirect 2.0.0 - 0 3"
        ]
    );
    assert_eq!(
        rows(&conn, "SELECT child, parent, kind FROM bf_lock_edge"),
        ["1 0 10", "1 2 10", "2 1 10"]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT m.manifest_path, f.path, l.roots_state, l.reason, r.entry, r.kind
               FROM bf_lock_module l JOIN module m ON m.id = l.module_id
               JOIN bf_lockfile f ON f.id = l.lockfile_id
               JOIN bf_lock_root r ON r.module_id = l.module_id"
        ),
        ["b/package.json b/package-lock.json read - 0 5"]
    );
    assert_eq!(
        rows(&conn, "SELECT entry, grp FROM bf_lock_loose"),
        ["0 7", "1 7"]
    );
}

fn edges_cap(n: usize) -> ExtractOptions {
    ExtractOptions {
        snapshot_edges: n,
        ..opts()
    }
}

/// Each lockfile has 3 edges. The budget is the snapshot's, and a content
/// that is already stored costs as much as a new one.
#[test]
fn the_edge_budget_is_per_snapshot_and_counts_stored_content() {
    let mut repo = Repo::new("edges");
    let files = [
        ("a/package-lock.json", LOCK),
        ("a/package.json", PKG),
        ("b/package-lock.json", LOCK),
        ("b/package.json", PKG),
    ];
    repo.pin("refs/heads/both", &files);
    // The same input again: the cached output must not have lost anything.
    repo.pin("refs/heads/both2", &files);
    repo.pin("refs/heads/second", &files[2..]);
    let gone = "0 not_read snapshot_budget not_read snapshot_budget";
    let conn = repo.build(&[&Stub::default()], &edges_cap(5));
    assert_eq!(
        occurrences(&conn),
        [
            "refs/heads/both a/package-lock.json 1 read - read -".to_string(),
            format!("refs/heads/both b/package-lock.json {gone}"),
            "refs/heads/both2 a/package-lock.json 1 read - read -".to_string(),
            format!("refs/heads/both2 b/package-lock.json {gone}"),
            "refs/heads/second b/package-lock.json 1 read - read -".to_string(),
        ]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT s.ref_name, m.manifest_path, l.roots_state,
                    (SELECT count(*) FROM bf_lock_root r WHERE r.module_id = m.id)
               FROM bf_lock_module l JOIN module m ON m.id = l.module_id
               JOIN snapshot s ON s.id = m.snapshot_id ORDER BY 1, 2"
        ),
        [
            "refs/heads/both a/package.json read 1",
            "refs/heads/both b/package.json not_read 0",
            "refs/heads/both2 a/package.json read 1",
            "refs/heads/both2 b/package.json not_read 0",
            "refs/heads/second b/package.json read 1",
        ]
    );
    let conn = repo.build(&[&Stub::default()], &edges_cap(6));
    assert!(
        occurrences(&conn)
            .iter()
            .all(|o| o.ends_with("1 read - read -"))
    );
    // Nobody reads it: then the file holds none of it either.
    let conn = repo.build(&[&Stub::default()], &edges_cap(2));
    assert!(occurrences(&conn).iter().all(|o| o.ends_with(gone)));
    for t in ["bf_lock", "bf_lock_entry", "bf_lock_edge"] {
        assert_eq!(n(&conn, t), 0, "{t}");
    }
}

/// A lockfile that does not fit uses up nothing, so a smaller one after it
/// is still read.
#[test]
fn a_smaller_lockfile_is_read_after_one_that_does_not_fit() {
    let mut repo = Repo::new("overflow");
    let all = "[[1, 0], [2, 1], [1, 2]]";
    let two = LOCK.replace(all, "[[1, 0], [2, 1]]");
    let one = LOCK.replace(all, "[[1, 0]]");
    repo.pin(
        "refs/heads/main",
        &[
            ("a/package-lock.json", &two),
            ("b/package-lock.json", LOCK),
            ("c/package-lock.json", &one),
            ("d/package-lock.json", &one),
        ],
    );
    let conn = repo.build(&[&Stub::default()], &edges_cap(3));
    assert_eq!(
        occurrences(&conn),
        [
            "refs/heads/main a/package-lock.json 1 read - read -",
            "refs/heads/main b/package-lock.json 0 not_read snapshot_budget not_read \
             snapshot_budget",
            "refs/heads/main c/package-lock.json 1 read - read -",
            "refs/heads/main d/package-lock.json 0 not_read snapshot_budget not_read \
             snapshot_budget",
        ]
    );
}

/// Parser groups take from the budget in their order, not by path. What one
/// snapshot has no room for is still there for the next one with the same
/// files, whose copy comes from the cache.
#[test]
fn a_snapshot_without_room_takes_nothing_from_another() {
    let mut repo = Repo::new("groups");
    repo.pin(
        "refs/heads/a",
        &[("Cargo.lock", LOCK), ("package-lock.json", LOCK)],
    );
    repo.pin("refs/heads/b", &[("Cargo.lock", LOCK)]);
    repo.pin(
        "refs/heads/c",
        &[("Cargo.lock", LOCK), ("package-lock.json", LOCK)],
    );
    let cargo = Stub {
        cargo: true,
        ..Stub::default()
    };
    let conn = repo.build(&[&Stub::default(), &cargo], &edges_cap(4));
    assert_eq!(
        occurrences(&conn),
        [
            "refs/heads/a Cargo.lock 0 not_read snapshot_budget not_read snapshot_budget",
            "refs/heads/a package-lock.json 1 read - read -",
            "refs/heads/b Cargo.lock 1 read - read -",
            "refs/heads/c Cargo.lock 0 not_read snapshot_budget not_read snapshot_budget",
            "refs/heads/c package-lock.json 1 read - read -",
        ]
    );
    // The same bytes under another name are another content.
    assert_eq!(
        rows(&conn, "SELECT format FROM bf_lock ORDER BY 1"),
        ["cargo", "npm"]
    );
}

/// 50,000 loose rows fit in a snapshot: the sixth lockfile with 10,000 has
/// none, and says that its edges are not known.
#[test]
fn the_cap_on_loose_rows_of_a_snapshot_is_disclosed() {
    let mut repo = Repo::new("loose");
    let lock = LOCK.replace("\"edges\"", "\"loose\": 10000, \"edges\"");
    let paths: Vec<String> = (0..6).map(|i| format!("p{i}/package-lock.json")).collect();
    let files: Vec<(&str, &str)> = paths.iter().map(|p| (p.as_str(), lock.as_str())).collect();
    repo.pin("refs/heads/main", &files);
    let conn = repo.build(&[&Stub::default()], &opts());
    assert_eq!(n(&conn, "bf_lock_loose"), 50_000);
    let o = occurrences(&conn);
    assert!(
        o[..5].iter().all(|o| o.ends_with("1 read - read -")),
        "{o:?}"
    );
    assert_eq!(
        o[5],
        "refs/heads/main p5/package-lock.json 1 read - not_read loose_cap"
    );
}

/// What a corpus and the cache keep of a graph is its id.
#[test]
fn no_graph_stays_in_memory() {
    let mut repo = Repo::new("memory");
    let files = [("package.json", PKG), ("package-lock.json", LOCK)];
    repo.pin("refs/heads/a", &files);
    repo.pin("refs/heads/b", &files);
    let mut w = GraphWriter::scratch().unwrap();
    let corpus = repo.extract(&[&Stub::default()], &opts(), &mut w).unwrap();
    let ids: Vec<i64> = corpus
        .snapshots
        .iter()
        .flat_map(|s| &s.output.locks)
        .map(|l| match &l.content {
            LockContent::Stored { lock_id, edges, .. } => {
                assert_eq!(*edges, 3);
                *lock_id
            }
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(ids, [1, 1]);
}

#[test]
fn an_id_from_another_database_is_refused() {
    let mut repo = Repo::new("foreign");
    repo.pin(
        "refs/heads/main",
        &[("package.json", PKG), ("package-lock.json", LOCK)],
    );
    let mut w = GraphWriter::scratch().unwrap();
    let mut corpus = repo.extract(&[&Stub::default()], &opts(), &mut w).unwrap();
    let resolved = resolve::resolve(&mut corpus);
    let mut conn = Connection::open_in_memory().unwrap();
    let err = store::write_conn(&mut conn, &corpus, &resolved, &[]).unwrap_err();
    assert!(
        format!("{err:#}").contains("not in this database"),
        "{err:#}"
    );
}

/// Two readings of one blob that differ mean that a reader looked at more
/// than the bytes. Neither may speak for both.
#[test]
fn two_readings_of_a_blob_that_differ_stop_the_build() {
    let mut repo = Repo::new("impure");
    repo.pin(
        "refs/heads/main",
        &[("a/package-lock.json", LOCK), ("b/package-lock.json", LOCK)],
    );
    let stub = Stub {
        impure: Some(AtomicU32::new(0)),
        ..Stub::default()
    };
    let mut w = GraphWriter::scratch().unwrap();
    let err = repo.extract(&[&stub], &opts(), &mut w).unwrap_err();
    assert!(format!("{err:#}").contains("two readings"), "{err:#}");
}

#[test]
fn an_occurrence_with_another_blob_does_not_count() {
    let mut repo = Repo::new("wrongblob");
    repo.pin("refs/heads/main", &[("package-lock.json", LOCK)]);
    let stub = Stub {
        wrong_blob: true,
        ..Stub::default()
    };
    let conn = repo.build(&[&stub], &opts());
    assert_eq!(
        occurrences(&conn),
        [
            "refs/heads/main package-lock.json 0 not_read format_not_parsed not_read \
          format_not_parsed"
        ]
    );
}

/// The entry points without a database to write to give the same graph.
#[test]
fn a_corpus_that_holds_its_graphs_gives_the_same_tables() {
    let mut repo = Repo::new("inmemory");
    repo.pin(
        "refs/heads/a",
        &[("package.json", PKG), ("package-lock.json", LOCK)],
    );
    repo.pin("refs/heads/b", &[("x/package-lock.json", LOCK)]);
    let stub = Stub::default();
    let parsers: [&dyn EcosystemParser; 1] = [&stub];
    let direct = repo.build(&parsers, &opts());
    let mut corpus = lanternfish_deps::extract_corpus_with(
        &repo.manifest(),
        &[],
        &parsers,
        &Limits::DEFAULT,
        Some(&mut ExtractCache::default()),
        |_| {},
    )
    .unwrap();
    let resolved = resolve::resolve(&mut corpus);
    let mut held = Connection::open_in_memory().unwrap();
    store::write_conn(&mut held, &corpus, &resolved, &[]).unwrap();
    for t in [
        "bf_lock",
        "bf_lock_entry",
        "bf_lock_edge",
        "bf_lockfile",
        "bf_lock_module",
        "bf_lock_root",
        "dependency",
    ] {
        let sql = format!("SELECT * FROM {t}");
        assert_eq!(rows(&direct, &sql), rows(&held, &sql), "{t}");
        assert!(n(&held, t) > 0, "{t}");
    }
}

/// The command takes the index's globs and records them in the graph.
#[test]
fn the_build_command_excludes_and_records_the_globs() {
    let mut repo = Repo::new("cli");
    repo.pin(
        "refs/heads/main",
        &[("package.json", PKG), ("package-lock.json", LOCK)],
    );
    let manifest = repo.root.join("m.json");
    std::fs::write(&manifest, serde_json::to_vec(&repo.manifest()).unwrap()).unwrap();
    let out = repo.root.join("out/g.db");
    let build = |globs: &[&str]| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_lanternfish-deps"));
        cmd.args(["build", "--manifest"]).arg(&manifest);
        cmd.arg("--out").arg(&out);
        for g in globs {
            cmd.args(["--never-index-content", g]);
        }
        cmd.output().unwrap()
    };
    let recorded = "SELECT value FROM meta WHERE key = 'never_index_content'";
    for (globs, want, read) in [
        (&[][..], "[]", "read -"),
        (
            &["x/**", "*.json"][..],
            r#"["x/**","*.json"]"#,
            "not_read excluded_by_config",
        ),
    ] {
        let o = build(globs);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        let conn = open_read_only(&out).unwrap();
        assert_eq!(rows(&conn, recorded), [want]);
        assert_eq!(
            rows(
                &conn,
                "SELECT entries_state, entries_reason FROM bf_lockfile"
            ),
            [read]
        );
    }
    assert!(!build(&["src/{a"]).status.success(), "an invalid glob");
}

/// The keys of the hash maps differ from one process to the next, so what
/// goes by their order does too. The same input gives the same graph, byte for
/// byte, and what comes from the cache is what is read again.
#[test]
fn every_process_builds_the_same_graph() {
    let mut repo = Repo::new("same");
    // Names of which one is behind a link and the others are nowhere.
    let names: Vec<String> = (0..6).map(|i| format!("\"gone{i}\"")).collect();
    let (gone, app) = (names.join(","), "\"dependencies\":{\"a\":\"1\"}");
    let npm = format!("{{\"workspaces\":[{gone},\"p/x\"],{app}}}");
    let locked = format!(
        "{{\"lockfileVersion\":3,\"packages\":{{\"\":{{{app}}},\
         \"node_modules/a\":{{\"version\":\"1.2.0\"}}}}}}"
    );
    let package = "[package]\nname = \"app\"\nversion = \"0.1.0\"\n";
    let features: String = (0..20)
        .map(|i| format!("f{i} = [\"c{i}\", \"f{}\"]\n", (i + 7) % 20))
        .collect();
    let optional: String = (0..20)
        .map(|i| format!("c{i} = {{ path = \"c{i}\", optional = true }}\n"))
        .collect();
    let cargo = format!(
        "{package}[workspace]\nmembers = [{gone}, \"p/x\"]\n\
         [dependencies]\n{optional}[features]\n{features}"
    );
    let crates: Vec<(String, String)> = (0..20)
        .map(|i| {
            (
                format!("cargo/c{i}/Cargo.toml"),
                package.replace("app", &format!("c{i}")),
            )
        })
        .collect();
    let cargo_lock = "version = 4\n\n[[package]]\nname = \"app\"\nversion = \"0.1.0\"\n";
    // More than the search for the scopes of a Python lockfile goes through:
    // what it does not come to depends on where it starts.
    let declared: Vec<String> = (0..40).map(|i| format!("\"d{i}\"")).collect();
    let python = format!(
        "[project]\nname = \"app\"\ndependencies = [{}]\n",
        declared.join(",")
    );
    let uv: String = (0..40)
        .map(|i| {
            let deps: String = (0..60)
                .map(|k| format!("{{ name = \"x{i}-{k}\" }},"))
                .collect();
            format!(
                "[[package]]\nname = \"d{i}\"\nversion = \"1.0\"\ndependencies = [{deps}]\n\
                 [[package]]\nname = \"x{i}-59\"\nversion = \"1.0\"\n"
            )
        })
        .collect();
    let mut files: Vec<(&str, &[u8], &str)> = vec![
        ("100644", b"npm/package.json", &npm),
        ("100644", b"npm/package-lock.json", &locked),
        ("120000", b"npm/p", "../elsewhere"),
        ("100644", b"cargo/Cargo.toml", &cargo),
        ("100644", b"cargo/Cargo.lock", cargo_lock),
        ("120000", b"cargo/p", "../elsewhere"),
        ("100644", b"py/pyproject.toml", &python),
        ("100644", b"py/uv.lock", &uv),
    ];
    files.extend(crates.iter().map(|(p, t)| ("100644", p.as_bytes(), &**t)));
    repo.pin_entries("refs/heads/main", &files);
    repo.pin_entries("refs/heads/other", &files);
    let manifest = repo.root.join("m.json");
    std::fs::write(&manifest, serde_json::to_vec(&repo.manifest()).unwrap()).unwrap();
    let build = |n: usize| {
        let out = repo.root.join(format!("g{n}.db"));
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_lanternfish-deps"))
            .args([
                "build",
                "--all-refs",
                "--verify-cache-every",
                "1",
                "--manifest",
            ])
            .arg(&manifest)
            .arg("--out")
            .arg(&out)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        // The time of the build is in it.
        let conn = Connection::open(&out).unwrap();
        let timeless = "UPDATE meta SET value = '' WHERE key = 'built_at'; VACUUM;";
        conn.execute_batch(timeless).unwrap();
        drop(conn);
        std::fs::read(&out).unwrap()
    };
    let first = build(0);
    for n in 1..16 {
        assert!(build(n) == first, "process {n} built another graph");
    }
}

/// A build that fails takes its unfinished file with it. The graph that is
/// served stays as it is.
#[test]
fn a_failed_build_leaves_the_served_graph_and_nothing_else() {
    let mut repo = Repo::new("failed");
    repo.pin("refs/heads/main", &[("package.json", PKG)]);
    let mut broken = repo.manifest();
    broken.repos[0].mirror_path = repo.root.join("missing.git");
    let manifest = repo.root.join("m.json");
    std::fs::write(&manifest, serde_json::to_vec(&broken).unwrap()).unwrap();
    let dir = repo.root.join("out");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("g.db"), "served").unwrap();
    let o = std::process::Command::new(env!("CARGO_BIN_EXE_lanternfish-deps"))
        .args(["build", "--manifest"])
        .arg(&manifest)
        .arg("--out")
        .arg(dir.join("g.db"))
        .output()
        .unwrap();
    assert!(!o.status.success());
    let left: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["g.db"]);
    assert_eq!(std::fs::read(dir.join("g.db")).unwrap(), b"served");
}

/// Two builds to one place: the second takes the name of the temporary file.
/// The first must neither delete that file nor put it in service.
#[test]
fn a_build_leaves_the_unfinished_file_of_another_alone() {
    let mut repo = Repo::new("twobuilds");
    repo.pin("refs/heads/main", &[("package.json", PKG)]);
    let path = repo.root.join("g.db");
    let tmp = repo.root.join("g.db.tmp");
    let failed = GraphWriter::create(&path).unwrap();
    let mut late = GraphWriter::create(&path).unwrap();
    let mut corpus = repo
        .extract(&[&Stub::default()], &opts(), &mut late)
        .unwrap();
    let resolved = resolve::resolve(&mut corpus);
    let last = GraphWriter::create(&path).unwrap();
    drop(failed);
    assert!(tmp.exists());
    let err = late.finish(&corpus, &resolved, &[], None).unwrap_err();
    assert!(format!("{err:#}").contains("another build"), "{err:#}");
    assert!(tmp.exists());
    assert!(!path.exists());
    drop(last);
    assert!(!tmp.exists());
}

/// A lockfile or a manifest that was not read counts once, whatever kept it
/// from being read: an answer about indirect packages has it in one place of
/// its count, and one about direct ones names the manifest and no lockfile.
#[test]
fn a_file_that_is_not_read_counts_once() {
    use lanternfish_deps::facts::{indirect, manifests};
    const NONE: &str = r#"{"name":"app"}"#;
    const PY: &str = "[project]\nname = \"p\"\ndependencies = [\"left\"]\n";
    const UV: &str = "version = 1\n[[package]]\nname = \"left\"\nversion = \"1.0\"\n";
    type Entry = (&'static str, &'static [u8], &'static str);
    // The files, the globs, `modules unclaimed locked`, and the manifests.
    type Case = (
        &'static [Entry],
        &'static [&'static str],
        &'static str,
        &'static [&'static str],
    );
    let cases: &[Case] = &[
        (&[("100644", b"package.json", NONE)], &[], "0 0 0", &[]),
        // A lockfile beside a manifest that declares nothing.
        (
            &[
                ("100644", b"package.json", NONE),
                ("100644", b"yarn.lock", ""),
            ],
            &["yarn.lock"],
            "1 0 1",
            &[],
        ),
        (
            &[
                ("100644", b"package.json", NONE),
                ("120000", b"yarn.lock", "x"),
            ],
            &[],
            "1 0 1",
            &[],
        ),
        // One without a manifest: no parser, the build's own choice, a link,
        // and a path that is not UTF-8.
        (&[("100644", b"k/yarn.lock", "")], &["k/**"], "1 1 0", &[]),
        (&[("120000", b"k/yarn.lock", "x")], &[], "1 1 0", &[]),
        (&[("100644", b"k\xff/Cargo.lock", "")], &[], "1 1 0", &[]),
        (&[("120000", b"test/yarn.lock", "x")], &[], "0 0 0", &[]),
        // A manifest that is a link, alone and beside such a lockfile.
        (
            &[("120000", b"package.json", "x")],
            &[],
            "1 1 0",
            &["package.json"],
        ),
        (
            &[
                ("120000", b"package.json", "x"),
                ("120000", b"yarn.lock", "x"),
            ],
            &[],
            "1 1 0",
            &["package.json"],
        ),
        // The configuration keeps no manifest from being read.
        (
            &[("100644", b"package.json", NONE)],
            &["package.json"],
            "0 0 0",
            &[],
        ),
        (
            &[
                ("100644", b"pyproject.toml", PY),
                ("100644", b"uv.lock", UV),
            ],
            &[],
            "0 0 0",
            &[],
        ),
        (
            &[
                ("100644", b"pyproject.toml", PY),
                ("100644", b"uv.lock", UV),
            ],
            &["uv.lock"],
            "1 0 1",
            &[],
        ),
    ];
    for (i, (files, globs, count, named)) in cases.iter().enumerate() {
        let mut repo = Repo::new(&format!("once-{i}"));
        repo.pin_entries("refs/heads/main", files);
        let conn = build_with_real_readers(&repo, &never(globs));
        let q = indirect::Query::default();
        let all = lanternfish_deps::query::Visible::All;
        let u = indirect::unread(&conn, &q, &all).unwrap();
        let got = format!("{} {} {}", u.modules, u.unclaimed, u.locked);
        assert_eq!(got, *count, "case {i}");
        let found = manifests::unread(&conn, &[q], &all).unwrap().files;
        let found: Vec<&str> = found.keys().map(|(_, _, path)| path.as_str()).collect();
        assert_eq!(found, *named, "case {i}");
    }
}

/// Two refs that differ by a link, or by a manifest that is not read, do not
/// share what was parsed: both lists are part of the key of the cache.
#[test]
fn what_is_not_read_is_part_of_the_key_of_the_cache() {
    const ROOT: &str = r#"{"name":"r","workspaces":["p/*"],"dependencies":{"a":"1"}}"#;
    const OWN: &str = r#"{"lockfileVersion":3,"packages":{
        "":{"name":"r","workspaces":["p/*"],"dependencies":{"a":"1"}},
        "node_modules/a":{"version":"1.2.0"}}}"#;
    let plain: Vec<(&str, &[u8], &str)> = vec![
        ("100644", b"w/package.json", ROOT),
        ("100644", b"w/package-lock.json", OWN),
    ];
    let with = |entry: (&'static str, &'static [u8], &'static str)| {
        let mut all = plain.clone();
        all.push(entry);
        all
    };
    let mut repo = Repo::new("key");
    repo.pin_entries("refs/heads/a", &plain);
    repo.pin_entries("refs/heads/b", &with(("120000", b"w/p/x", "../../x")));
    repo.pin_entries("refs/heads/c", &with(("120000", b"package.json", "x")));
    let conn = build_with_real_readers(&repo, &opts());
    let states = rows(
        &conn,
        "SELECT s.ref_name, b.roots_state, b.reason FROM bf_lock_module b
           JOIN module m ON m.id = b.module_id JOIN snapshot s ON s.id = m.snapshot_id
          ORDER BY s.ref_name",
    );
    assert_eq!(
        states,
        [
            "refs/heads/a read -",
            "refs/heads/b partial declaration_not_compared",
            "refs/heads/c partial declaration_not_compared",
        ]
    );
}

/// A graph by either side of the merge, or by an older version, is outdated:
/// its rows and notes lack what the other side reads.
#[test]
fn a_graph_of_an_older_resolver_is_outdated() {
    use lanternfish_deps::facts::store::is_current;
    let mut repo = Repo::new("older");
    repo.pin("refs/heads/main", &[("package.json", PKG)]);
    drop(build_with_real_readers(&repo, &opts()));
    let conn = Connection::open(repo.root.join("g.db")).unwrap();
    assert!(is_current(&conn));
    for old in 5..=15 {
        let sql = "UPDATE meta SET value = ?1 WHERE key = 'bf_resolver_version'";
        assert_eq!(conn.execute(sql, [old.to_string()]).unwrap(), 1);
        assert!(!is_current(&conn), "{old}");
    }
}
