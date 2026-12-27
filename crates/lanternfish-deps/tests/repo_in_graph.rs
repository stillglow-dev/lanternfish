//! A repository is in the graph for a caller if the graph was built with a ref
//! of it that they see. Of one that the graph has other refs of only, each
//! query is told what it is told of a graph without it: asked for by name, as
//! the publisher of a package, as the target of a clone URL, as a parent POM
//! and as a dependent.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use lanternfish_core::git::{git_cmd, hardened_git};
use lanternfish_core::{HashAlgo, Manifest, RefEntry, RepoEntry};

const MAIN: &str = "refs/heads/main";
const LATER: &str = "refs/heads/later";
const TAG: &str = "refs/tags/v1";
/// The repositories: one that uses the others, the two of one URL, and one that
/// uses `h/lib`.
const REPOS: [&str; 4] = ["h/app", "h/lib", "h/twin", "h/user"];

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
    let mut to = child.stdin.take().unwrap();
    to.write_all(input.as_bytes()).unwrap();
    drop(to);
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn pom(id: &str, more: &str) -> String {
    format!(
        "<project>\n<groupId>g</groupId>\n<artifactId>{id}</artifactId>\n<version>1</version>\n{more}\n</project>\n"
    )
}

/// The files of a repository; a gitlink has no text.
fn files(id: &str) -> Vec<(&'static str, String)> {
    let app = r#"{"name": "app", "version": "1.0.0", "dependencies": {
  "lib": "^1",
  "by-url": "git+https://h.test/lib.git"
}}"#;
    let parent = "<parent>\n<groupId>g</groupId>\n<artifactId>lib</artifactId>\n<version>1</version>\n<relativePath/>\n</parent>";
    let managed = "<dependencyManagement><dependencies><dependency>\n<groupId>x</groupId>\n<artifactId>y</artifactId>\n<version>7</version>\n</dependency></dependencies></dependencyManagement>";
    let used = "<dependencies><dependency>\n<groupId>x</groupId>\n<artifactId>y</artifactId>\n</dependency></dependencies>";
    match id {
        "h/app" => vec![
            (
                ".gitmodules",
                "[submodule \"sub\"]\n\tpath = sub\n\turl = https://h.test/lib.git\n".into(),
            ),
            ("package.json", app.into()),
            ("pom.xml", pom("app", &format!("{parent}\n{used}"))),
            ("sub", String::new()),
        ],
        "h/lib" => vec![
            (
                "package.json",
                r#"{"name": "lib", "version": "1.2.0", "dependencies": {"dep": "^3"}}"#.into(),
            ),
            ("pom.xml", pom("lib", managed)),
        ],
        "h/twin" => vec![(
            "package.json",
            r#"{"name": "dep", "version": "3.0.0"}"#.into(),
        )],
        _ => vec![(
            "package.json",
            r#"{"name": "user", "version": "1.0.0", "dependencies": {"lib": "^1"}}"#.into(),
        )],
    }
}

/// The graph of these repositories, each with `main` and `h/lib` with a tag too.
fn graph(root: &Path, name: &str, repos: &[&str], all_refs: bool) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    let mut entries = Vec::new();
    // The submodule is at the commit of `h/lib`, whether that is there or not.
    let mut pin = String::new();
    for id in ["h/lib", "h/app", "h/twin", "h/user"] {
        let mirror = dir.join(format!("{}.git", id.replace('/', "-")));
        let mut init = hardened_git();
        init.args(["init", "-q", "--bare"]).arg(&mirror);
        assert!(init.status().unwrap().success());
        let mut rows = String::new();
        for (path, text) in files(id) {
            rows += &if text.is_empty() {
                format!("160000 commit {}\t{path}\n", pin)
            } else {
                let blob = git(&mirror, &["hash-object", "-w", "--stdin"], &text);
                format!("100644 blob {blob}\t{path}\n")
            };
        }
        let tree = git(&mirror, &["mktree", "--missing"], &rows);
        let commit = git(&mirror, &["commit-tree", &tree, "-m", id], "");
        if id == "h/lib" {
            pin = commit.clone();
        }
        if !repos.contains(&id) {
            continue;
        }
        let names: &[&str] = if id == "h/lib" { &[MAIN, TAG] } else { &[MAIN] };
        for name in names {
            git(&mirror, &["update-ref", name, &commit], "");
        }
        entries.push(RepoEntry {
            repo_id: id.to_string(),
            host: "h".into(),
            clone_url: match id {
                "h/lib" => "https://h.test/lib.git".into(),
                "h/twin" => "ssh://git@h.test/lib.git".into(),
                _ => format!("https://{id}.git"),
            },
            mirror_path: mirror,
            hash_algo: HashAlgo::Sha1,
            default_branch: MAIN.into(),
            refs: names
                .iter()
                .map(|n| RefEntry {
                    name: n.to_string(),
                    commit: commit.clone(),
                    root_tree: tree.clone(),
                })
                .collect(),
        });
    }
    entries.sort_by(|a, b| a.repo_id.cmp(&b.repo_id));
    let manifest = Manifest {
        format_version: 1,
        tier: "in-graph".into(),
        repos: entries,
    };
    manifest.validate().unwrap();
    let path = dir.join("manifest.json");
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let db = dir.join("deps.db");
    let mut build = Command::new(env!("CARGO_BIN_EXE_lanternfish-deps"));
    build.arg("build").arg("--manifest").arg(&path);
    build.arg("--out").arg(&db);
    if all_refs {
        build.arg("--all-refs");
    }
    let ran = build.output().unwrap();
    assert!(ran.status.success(), "{ran:?}");
    db
}

/// Every query, about every repository and package.
fn questions() -> Vec<Vec<&'static str>> {
    let mut all = Vec::new();
    for id in REPOS {
        for q in ["dependencies", "publishes", "impact", "build-facts"] {
            all.push(vec![q, id]);
        }
        for at in [MAIN, LATER, TAG] {
            all.push(vec!["build-facts", id, "--ref", at]);
        }
        all.push(vec!["dependencies", id, "--include-internal"]);
        all.push(vec!["impact", id, "--include-test", "--include-other"]);
    }
    for c in [
        "npm:lib",
        "npm:dep",
        "npm:by-url",
        "maven:g:lib",
        "maven:x:y",
        "git-submodule:h.test/lib",
    ] {
        for q in ["dependents", "resolve", "resolved-versions"] {
            all.push(vec![q, c]);
        }
    }
    all
}

/// The exit code, the answer and the error text.
fn ask(db: &Path, visible: &[String], question: &[&str]) -> (Option<i32>, String, String) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_lanternfish-deps"));
    cmd.args(["query", "--include-nonprimary", "--include-transitive"]);
    cmd.arg("--db").arg(db);
    for v in visible {
        cmd.args(["--visible", v]);
    }
    let ran = cmd.args(question).output().unwrap();
    (
        ran.status.code(),
        String::from_utf8(ran.stdout).unwrap(),
        String::from_utf8(ran.stderr).unwrap(),
    )
}

/// All answers from `db` are those from `without`, which does not have the
/// repositories `gone`.
fn same(db: &Path, without: &Path, visible: &[String], gone: &[&str]) {
    for q in questions() {
        let got = ask(db, visible, &q);
        assert_eq!(got, ask(without, visible, &q), "{q:?} for {visible:?}");
        if gone.contains(&q[1]) {
            let says = format!("Error: unknown repo {:?}\n", q[1]);
            assert_eq!(got, (Some(1), String::new(), says), "{q:?}");
        }
    }
}

fn at(repos: &[&str], name: &str) -> Vec<String> {
    repos.iter().map(|id| format!("{id}@{name}")).collect()
}

#[test]
fn a_repository_of_which_the_graph_has_no_ref_that_is_seen_is_not_in_it() {
    let root = std::env::temp_dir().join(format!("lf-in-graph-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for all_refs in [true, false] {
        let name = |n: &str| format!("{n}-{all_refs}");
        let full = graph(&root, &name("full"), &REPOS, all_refs);
        for gone in [
            &["h/lib"][..],
            &["h/twin"],
            &["h/user"],
            &["h/lib", "h/twin"],
        ] {
            let rest: Vec<&str> = REPOS.into_iter().filter(|r| !gone.contains(r)).collect();
            let without = graph(
                &root,
                &name(&gone.join("+").replace('/', "-")),
                &rest,
                all_refs,
            );
            // By ref: they see a ref of these that the graph does not have.
            let mut visible = at(&rest, MAIN);
            visible.extend(at(gone, LATER));
            same(&full, &without, &visible, gone);
            // By repository: all that the graph has of the others.
            let rest: Vec<String> = rest.iter().map(|r| r.to_string()).collect();
            same(&full, &without, &rest, gone);
        }
        // Who sees one of its refs is told of it, also where only the name and
        // the commit of that ref are recorded: a graph of the default branches.
        let mut visible = at(&["h/app", "h/user"], MAIN);
        visible.extend(at(&["h/lib"], TAG));
        let (code, out, err) = ask(&full, &visible, &["dependencies", "h/app"]);
        assert_eq!(code, Some(0), "{err}");
        let answer: serde_json::Value = serde_json::from_str(&out).unwrap();
        let mut rows = answer["results"].as_array().unwrap().iter();
        let sub = rows.find(|e| e["coordinate"] == "git-submodule:h.test/lib");
        let sub = sub.unwrap();
        assert_eq!(sub["resolution"]["kind"], "cross-repo", "{sub}");
        assert_eq!(sub["resolution"]["repo"], "h/lib", "{sub}");
        assert_eq!(sub["pin"]["exact_tag"], TAG, "{sub}");
        let there = ask(&full, &visible, &["dependencies", "h/lib"]);
        assert_eq!(there.0, Some(0), "{there:?}");
        // Who sees all of them is told of both.
        let (_, out, _) = ask(&full, &[], &["dependencies", "h/app"]);
        assert!(out.contains("h/twin") && out.contains("h/lib"), "{out}");
    }
    std::fs::remove_dir_all(&root).unwrap();
}
