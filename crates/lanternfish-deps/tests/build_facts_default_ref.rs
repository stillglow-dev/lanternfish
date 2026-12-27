//! `lanternfish-deps query build-facts` without `--ref`: the ref is chosen
//! among those that `--visible` names, and the answer is that of a graph
//! which holds no other ref.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use lanternfish_core::git::{git_cmd, hardened_git};
use lanternfish_core::{HashAlgo, Manifest, RefEntry, RepoEntry};

fn git(dir: &Path, args: &[&str], input: &str) -> String {
    let mut cmd = git_cmd(dir);
    for who in ["AUTHOR", "COMMITTER"] {
        cmd.env(format!("GIT_{who}_NAME"), "t")
            .env(format!("GIT_{who}_EMAIL"), "t@example.test")
            .env(format!("GIT_{who}_DATE"), "@1262304000 +0000");
    }
    let mut child = cmd
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

/// A repository with these branches, the first of them its default. What a
/// branch depends on is called after it.
fn repo(dir: &Path, id: &str, branches: &[&str]) -> RepoEntry {
    let mirror = dir.join(format!("{}.git", id.replace('/', "-")));
    let mut init = hardened_git();
    init.args(["init", "-q", "--bare"]).arg(&mirror);
    assert!(init.status().unwrap().success());
    let mut refs: Vec<RefEntry> = branches
        .iter()
        .map(|b| {
            let json = format!(r#"{{"name": "x", "dependencies": {{"dep-{b}": "^1"}}}}"#);
            let blob = git(&mirror, &["hash-object", "-w", "--stdin"], &json);
            let row = format!("100644 blob {blob}\tpackage.json\n");
            let tree = git(&mirror, &["mktree"], &row);
            let commit = git(&mirror, &["commit-tree", &tree, "-m", b], "");
            let name = format!("refs/heads/{b}");
            git(&mirror, &["update-ref", &name, &commit], "");
            RefEntry {
                name,
                commit,
                root_tree: tree,
            }
        })
        .collect();
    refs.sort_by(|a, b| a.name.cmp(&b.name));
    RepoEntry {
        repo_id: id.into(),
        host: "h".into(),
        clone_url: format!("https://{id}.git"),
        mirror_path: mirror,
        hash_algo: HashAlgo::Sha1,
        default_branch: format!("refs/heads/{}", branches[0]),
        refs,
    }
}

/// The graph of these repositories with all their refs, built by the program.
fn graph(root: &Path, name: &str, repos: &[(&str, &[&str])]) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let manifest = Manifest {
        format_version: 1,
        tier: "default-ref".into(),
        repos: repos.iter().map(|(id, b)| repo(&dir, id, b)).collect(),
    };
    manifest.validate().unwrap();
    let path = dir.join("manifest.json");
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let db = dir.join("deps.db");
    let ran = Command::new(env!("CARGO_BIN_EXE_lanternfish-deps"))
        .args(["build", "--all-refs", "--manifest"])
        .arg(&path)
        .arg("--out")
        .arg(&db)
        .output()
        .unwrap();
    assert!(ran.status.success(), "{ran:?}");
    db
}

/// The exit code, the answer and the error text.
type Said = (Option<i32>, String, String);

/// `build-facts` for `repo`, at `at` or without `--ref`.
fn ask(db: &Path, visible: &[&str], repo: &str, at: Option<&str>) -> Said {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lanternfish-deps"));
    cmd.args(["query", "--db"]).arg(db);
    for v in visible {
        cmd.args(["--visible", v]);
    }
    cmd.args(["build-facts", repo]);
    if let Some(at) = at {
        cmd.args(["--ref", at]);
    }
    let ran = cmd.output().unwrap();
    (
        ran.status.code(),
        String::from_utf8(ran.stdout).unwrap(),
        String::from_utf8(ran.stderr).unwrap(),
    )
}

const BLUE: &str = "refs/heads/blue";
const GREEN: &str = "refs/heads/green";
const MAIN: &str = "refs/heads/main";

fn failed(says: &str) -> Said {
    (Some(1), String::new(), format!("Error: {says}\n"))
}

/// The answer is there, for this ref, and with what this ref depends on.
fn is_of(said: &Said, at: &str) {
    assert_eq!(said.0, Some(0), "{said:?}");
    let answer: serde_json::Value = serde_json::from_str(&said.1).unwrap();
    assert_eq!(answer["ref"], at, "{answer}");
    let dep = at.replace("refs/heads/", "dep-");
    assert!(said.1.contains(&dep), "{answer}");
}

#[test]
fn the_default_ref_is_chosen_among_those_that_are_seen() {
    let root = std::env::temp_dir().join(format!("lf-default-ref-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let three: &[&str] = &["main", "blue", "green"];
    let all = graph(
        &root,
        "all",
        &[
            ("h/beside", three),
            ("h/one", &["blue"]),
            ("h/several", &["blue", "green"]),
            ("h/two", three),
        ],
    );
    let ids = ["h/beside", "h/one", "h/several", "h/two", "h/none"];

    // By ref: each answer is that of a graph with these refs and no others.
    let refs = [
        "h/beside@refs/heads/blue",
        "h/two@refs/heads/blue",
        "h/two@refs/heads/green",
    ];
    let only: &[(&str, &[&str])] = &[("h/beside", &["blue"]), ("h/two", &["blue", "green"])];
    let seen = graph(&root, "refs", only);
    for id in ids {
        for at in [None, Some(BLUE), Some(GREEN), Some(MAIN)] {
            let got = ask(&all, &refs, id, at);
            assert_eq!(got, ask(&seen, &refs, id, at), "{id} {at:?}");
            if ["h/one", "h/several", "h/none"].contains(&id) {
                assert_eq!(got, failed(&format!("unknown repo {id:?}")), "{at:?}");
            }
        }
    }
    is_of(&ask(&all, &refs, "h/beside", None), BLUE);
    assert_eq!(
        ask(&all, &refs, "h/two", None),
        failed(&format!("h/two: pass --ref (snapshots: {BLUE}, {GREEN})"))
    );

    // By repository: all refs of those that are named.
    let seen = graph(&root, "repos", &[("h/two", three)]);
    for id in ids {
        for at in [None, Some(BLUE), Some(MAIN)] {
            let got = ask(&all, &["h/two"], id, at);
            assert_eq!(got, ask(&seen, &["h/two"], id, at), "{id} {at:?}");
            if id != "h/two" {
                assert_eq!(got, failed(&format!("unknown repo {id:?}")), "{at:?}");
            }
        }
    }
    is_of(&ask(&all, &["h/two"], "h/two", None), MAIN);

    // Without --visible all of them count.
    is_of(&ask(&all, &[], "h/two", None), MAIN);
    is_of(&ask(&all, &[], "h/one", None), BLUE);
    assert_eq!(
        ask(&all, &[], "h/several", None),
        failed(&format!(
            "h/several: pass --ref (snapshots: {BLUE}, {GREEN})"
        ))
    );
    std::fs::remove_dir_all(&root).unwrap();
}
