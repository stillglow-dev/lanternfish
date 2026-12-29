//! A repository written object by object, and a server over it: names,
//! commits and trees no ordinary client writes. Include it as
//! `mod raw_repo;`.
#![allow(dead_code)]

use std::io::Write;
use std::process::Stdio;
use std::sync::Arc;

use lanternfish_core::git::hardened_git;
use lanternfish_core::{Engine, HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_index::SpikeEngine;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::history::HistoryConfig;
use lanternfish_server::principal::Principal;
use lanternfish_server::snapshot::{SpikeSnapshot, StaticSource};
use lanternfish_server::tools;
use lanternfish_server::toolset::Toolset;
use lanternfish_server::visibility::RefSetVisibility;
use serde_json::{Value, json};

pub const REPO: &str = "fixtures/sizes";
pub const PLAIN: (&str, &str) = ("A", "a@x");
/// What an answer may add to `response_bytes`: the envelope, the request's
/// own names, and the part of a commit's own data that is not counted.
pub const ENVELOPE_BYTES: usize = 32 << 10;

/// A bare repository written object by object, so a commit can hold what
/// `git commit-tree` would drop or clean.
pub struct Repo {
    pub dir: tempfile::TempDir,
    pub git_dir: std::path::PathBuf,
}

impl Repo {
    pub fn new() -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let git_dir = dir.path().join("r.git");
        Repo { dir, git_dir }.init()
    }

    /// An empty repository at `git_dir`, for a fixture that is kept.
    pub fn new_at(git_dir: std::path::PathBuf) -> Self {
        Self::open(git_dir).init()
    }

    /// The repository at `git_dir`, only read. `dir` is this process's own.
    pub fn open(git_dir: std::path::PathBuf) -> Self {
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        Repo { dir, git_dir }
    }

    fn init(self) -> Self {
        let init = hardened_git()
            .args(["init", "--bare", "-q"])
            .arg(&self.git_dir)
            .status()
            .unwrap();
        assert!(init.success());
        self
    }

    pub fn piped(&self, args: &[&str], input: &[u8]) -> String {
        let mut c = hardened_git()
            .arg("--git-dir")
            .arg(&self.git_dir)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input).unwrap();
        let out = c.wait_with_output().unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    pub fn blob(&self, content: &str) -> String {
        self.piped(&["hash-object", "-w", "--stdin"], content.as_bytes())
    }

    /// [`Repo::blob`] of each, by one git process.
    pub fn blobs(&self, contents: &[String]) -> Vec<String> {
        let files = tempfile::tempdir_in(self.dir.path()).unwrap();
        let mut paths = String::new();
        for (i, content) in contents.iter().enumerate() {
            let p = files.path().join(i.to_string());
            std::fs::write(&p, content).unwrap();
            paths.push_str(&format!("{}\n", p.display()));
        }
        let args = ["hash-object", "-w", "--no-filters", "--stdin-paths"];
        let ids = self.piped(&args, paths.as_bytes());
        let ids: Vec<String> = ids.lines().map(str::to_owned).collect();
        assert_eq!(ids.len(), contents.len());
        ids
    }

    /// A tree of `(name, blob id)`.
    pub fn tree(&self, files: &[(String, String)]) -> String {
        let listing: String = files
            .iter()
            .map(|(name, b)| format!("100644 blob {b}\t{name}\n"))
            .collect();
        self.piped(&["mktree"], listing.as_bytes())
    }

    pub fn file(&self, name: &str, content: &str) -> String {
        self.tree(&[(name.to_owned(), self.blob(content))])
    }

    /// The commit object as given: every parent, the identity `who` and
    /// the message, byte for byte.
    pub fn commit(
        &self,
        tree: &str,
        parents: &[String],
        who: (&str, &str),
        message: &str,
        n: usize,
    ) -> String {
        let mut o = format!("tree {tree}\n");
        for p in parents {
            o.push_str(&format!("parent {p}\n"));
        }
        let t = 1_700_000_000 + n;
        let (name, email) = who;
        for role in ["author", "committer"] {
            o.push_str(&format!("{role} {name} <{email}> {t} +0000\n"));
        }
        o.push('\n');
        o.push_str(message);
        self.piped(
            &["hash-object", "-t", "commit", "-w", "--stdin"],
            o.as_bytes(),
        )
    }

    /// What [`Repo::commit`] gives for each `(message, n)`, every commit the
    /// parent of the next: the same objects, stored the same way (loose,
    /// behind no ref), but written by one git process and not one for each.
    /// The id of the last.
    pub fn commits(&self, tree: &str, who: (&str, &str), all: &[(String, usize)]) -> String {
        let mut s = String::new();
        for (message, n) in all {
            let t = 1_700_000_000 + n;
            let (name, email) = who;
            s.push_str("commit refs/chain\nmark :1\n");
            for role in ["author", "committer"] {
                s.push_str(&format!("{role} {name} <{email}> {t} +0000\n"));
            }
            s.push_str(&format!("data {}\n{message}\n", message.len()));
            s.push_str(&format!("M 040000 {tree} \n\n"));
        }
        // The id of the last commit; and no ref is left behind.
        s.push_str("get-mark :1\nreset refs/chain\nfrom ");
        s.push_str(&"0".repeat(40));
        s.push_str("\n\ndone\n");
        let limit = "fastimport.unpackLimit=1000000";
        let args = ["-c", limit, "fast-import", "--quiet", "--done"];
        self.piped(&args, s.as_bytes())
    }

    /// The repository with `main` at `tip`.
    pub fn manifest(&self, tip: &str) -> Manifest {
        let root_tree = self.piped(&["rev-parse", &format!("{tip}^{{tree}}")], b"");
        let m = Manifest {
            format_version: lanternfish_core::manifest::MANIFEST_FORMAT_VERSION,
            tier: "fixtures".into(),
            repos: vec![RepoEntry {
                repo_id: REPO.into(),
                host: "fixtures.local".into(),
                clone_url: String::new(),
                mirror_path: self.git_dir.clone(),
                hash_algo: HashAlgo::Sha1,
                default_branch: "refs/heads/main".into(),
                refs: vec![RefEntry {
                    name: "refs/heads/main".into(),
                    commit: tip.to_owned(),
                    root_tree,
                }],
            }],
        };
        m.validate().unwrap();
        m
    }

    /// A server with `main` at `tip`, default budgets, the history tools
    /// served.
    pub fn core(&self, tip: &str) -> Core {
        self.core_with(tip, Toolset::default().with_history(true).unwrap())
    }

    /// [`Repo::core`] with these tools.
    pub fn core_with(&self, tip: &str, toolset: Toolset) -> Core {
        self.core_of(
            tip,
            CoreConfig {
                toolset,
                ..Default::default()
            },
        )
    }

    /// [`Repo::core`] with these limits.
    pub fn core_limited(&self, tip: &str, response_bytes: usize, max_output_bytes: u64) -> Core {
        self.core_of(
            tip,
            CoreConfig {
                toolset: Toolset::default().with_history(true).unwrap(),
                budgets: Budgets {
                    response_bytes,
                    ..Default::default()
                },
                history: HistoryConfig {
                    max_output_bytes,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
    }

    pub fn core_of(&self, tip: &str, cfg: CoreConfig) -> Core {
        let m = self.manifest(tip);
        let idx = self.dir.path().join("index");
        if !idx.exists() {
            std::fs::create_dir_all(&idx).unwrap();
            SpikeEngine::legacy_d2().index(&m, &idx).unwrap();
        }
        let clock = Arc::new(ManualClock::fixed());
        let sees = &["fixtures/*"][..];
        let vis = RefSetVisibility::from_rules([("bob", sees), ("alice", sees)], clock.now());
        Core::with_config(
            Arc::new(StaticSource::new(Arc::new(
                SpikeSnapshot::open(&m, &idx, 1).unwrap(),
            ))),
            Arc::new(vis.unwrap()),
            clock,
            cfg,
        )
    }
}

pub fn output(core: &Core, tool: &str, args: &Value) -> tools::ToolOutput {
    tools::call(
        core,
        &Principal::user("bob"),
        tool,
        args,
        CancelToken::new(),
    )
    .unwrap_or_else(|e| panic!("{tool}: {}", e.to_json()))
}

pub fn answer(core: &Core, tool: &str, args: &Value) -> Value {
    output(core, tool, args).structured
}

pub fn bytes(v: &Value) -> usize {
    serde_json::to_string(v).unwrap().len()
}

/// The answer's `budget` entries.
pub fn budget_entries(v: &Value) -> Vec<Value> {
    v["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["reason"] == "budget")
        .cloned()
        .collect()
}

/// `on_incomplete: "error"` refuses this call.
pub fn refused_in_error_mode(core: &Core, tool: &str, args: &Value) {
    let mut a = args.clone();
    a["on_incomplete"] = json!("error");
    let e = tools::call(core, &Principal::user("bob"), tool, &a, CancelToken::new())
        .map(|_| ())
        .unwrap_err();
    assert_eq!(e.code.as_str(), "incomplete", "{tool}");
}

/// Every page of `tool` for `args`, following the answer's cursor.
pub fn cursor_pages(core: &Core, tool: &str, args: &Value) -> Vec<Value> {
    let mut args = args.clone();
    let mut out = Vec::new();
    loop {
        assert!(out.len() < 1000, "{tool}: no progress");
        let v = answer(core, tool, &args);
        let cursor = v["results"]["cursor"].as_str().or(v["cursor"].as_str());
        let cursor = cursor.map(str::to_owned);
        out.push(v);
        let Some(c) = cursor else { return out };
        args["cursor"] = json!(c);
    }
}
