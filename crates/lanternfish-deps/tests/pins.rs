//! Submodule pins end to end (design build-facts §4, §9c "submodule pin",
//! §9d case 6): the build-native-02 shape on synthetic bare mirrors.
//!
//! A superproject pins five gitlinks into a library repo of the corpus:
//! - `sub-exact` at the commit tagged `v1.4.2` → `exact_tag`, linked to the
//!   library's publication version at the tag snapshot;
//! - `sub-ahead` three commits past `v1.4.2` → `ancestor_tag v1.4.2`,
//!   distance 3, `first_containing_tag v1.5.0`;
//! - `sub-orphan` on an untagged branch → `untagged_commit`;
//! - `sub-missing` at a commit the mirror lacks → `commit_not_in_mirror`
//!   (only to callers that see every ref by grant);
//! - `sub-secret` on a branch off `v1.4.2` some callers cannot see (leak
//!   case 6: its visible ancestor tags must not show either).
//!
//! Every leak check compares a hidden ref with the same corpus whose
//! manifest omits that ref (the mirror keeps its objects), byte for byte.
//! No network; git runs only through `lanternfish_core::git`.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use lanternfish_core::git::{git_cmd, hardened_git};
use lanternfish_core::{HashAlgo, Manifest, RefEntry, RepoEntry};
use lanternfish_deps::facts::pins;
use lanternfish_deps::query::{self, Filters, Visible};
use lanternfish_deps::{EcosystemParser, ExtractCache, Limits, resolve, store};
use rusqlite::Connection;

const LIB: &str = "example.test/lib";
const SUP: &str = "example.test/super";

fn git(dir: &Path, date: u32, args: &[&str], input: &[u8]) -> String {
    let mut cmd = git_cmd(dir);
    let when = format!("@{date} +0000");
    cmd.args(args)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.test")
        .env("GIT_AUTHOR_DATE", &when)
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.test")
        .env("GIT_COMMITTER_DATE", &when)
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

fn init(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
    let mut cmd = hardened_git();
    cmd.args(["init", "-q", "--bare"]).arg(dir);
    assert!(cmd.status().unwrap().success());
}

/// One commit whose tree holds `files` (`(mode, name, oid)`), on `parent`.
fn commit(dir: &Path, n: u32, files: &[(&str, &str, &str)], parent: Option<&str>) -> String {
    let mut input = Vec::new();
    for (mode, name, oid) in files {
        let kind = if *mode == "160000" { "commit" } else { "blob" };
        input.extend_from_slice(format!("{mode} {kind} {oid}\t{name}\0").as_bytes());
    }
    let tree = git(dir, 0, &["mktree", "-z", "--missing"], &input);
    let msg = format!("c{n}");
    let mut args = vec!["commit-tree", tree.as_str(), "-m", msg.as_str()];
    if let Some(p) = parent {
        args.extend(["-p", p]);
    }
    git(dir, 1000 + n, &args, b"")
}

fn blob(dir: &Path, text: &str) -> String {
    git(dir, 0, &["hash-object", "-w", "--stdin"], text.as_bytes())
}

fn pom(dir: &Path, version: &str) -> String {
    blob(
        dir,
        &format!(
            "<project><groupId>org.lib</groupId><artifactId>lib</artifactId><version>{version}</version></project>"
        ),
    )
}

fn entry(dir: &Path, name: &str, commit: &str) -> RefEntry {
    RefEntry {
        name: name.into(),
        commit: commit.into(),
        root_tree: git(dir, 0, &["rev-parse", &format!("{commit}^{{tree}}")], b""),
    }
}

struct Fixture {
    root: PathBuf,
    lib_refs: Vec<RefEntry>,
    sup_refs: Vec<RefEntry>,
    /// Commit of each submodule path.
    pins: Vec<(&'static str, String)>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn fixture(tag: &str) -> Fixture {
    let root = std::env::temp_dir().join(format!("lf-pins-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let lib = root.join("lib.git");
    init(&lib);
    let file = |v: &str| vec![("100644", "pom.xml", pom(&lib, v))];
    let tree = |v: &str| -> Vec<(String, String, String)> {
        file(v)
            .into_iter()
            .map(|(a, b, c)| (a.to_string(), b.to_string(), c))
            .collect()
    };
    let mk = |n: u32, v: &str, parent: Option<&str>| {
        let t = tree(v);
        let refs: Vec<(&str, &str, &str)> = t
            .iter()
            .map(|(a, b, c)| (a.as_str(), b.as_str(), c.as_str()))
            .collect();
        commit(&lib, n, &refs, parent)
    };
    let c0 = mk(0, "1.4.0", None);
    let c1 = mk(1, "1.4.2", Some(&c0));
    let c2 = mk(2, "1.4.3-SNAPSHOT", Some(&c1));
    let c3 = mk(3, "1.4.3-SNAPSHOT", Some(&c2));
    let c4 = mk(4, "1.4.3-SNAPSHOT", Some(&c3));
    let c5 = mk(5, "1.5.0", Some(&c4));
    let orphan = mk(10, "0.0.1", None);
    // On a branch of its own off v1.4.2: only `secret` reaches it.
    let secret = mk(20, "9.9.9", Some(&c1));
    let lib_refs = vec![
        entry(&lib, "refs/heads/main", &c5),
        entry(&lib, "refs/heads/orphan", &orphan),
        entry(&lib, "refs/heads/secret", &secret),
        entry(&lib, "refs/tags/v1.4.0", &c0),
        entry(&lib, "refs/tags/v1.4.2", &c1),
        entry(&lib, "refs/tags/v1.5.0", &c5),
    ];
    let missing = "ab".repeat(20);
    let pins = vec![
        ("sub-ahead", c4.clone()),
        ("sub-exact", c1.clone()),
        ("sub-missing", missing),
        ("sub-orphan", orphan),
        ("sub-secret", secret),
    ];
    let sup = root.join("super.git");
    init(&sup);
    let mut gm = String::new();
    for (p, _) in &pins {
        gm.push_str(&format!(
            "[submodule \"{p}\"]\n\tpath = {p}\n\turl = https://example.test/lib.git\n"
        ));
    }
    let gm = blob(&sup, &gm);
    let mut files = vec![("100644", ".gitmodules", gm.as_str())];
    for (p, c) in &pins {
        files.push(("160000", p, c.as_str()));
    }
    let s0 = commit(&sup, 0, &files, None);
    let sup_refs = vec![entry(&sup, "refs/heads/main", &s0)];
    Fixture {
        root,
        lib_refs,
        sup_refs,
        pins,
    }
}

/// The graph of the fixture with the library manifest refs `lib_refs`.
fn graph(f: &Fixture, lib_refs: &[RefEntry]) -> Connection {
    let repo = |id: &str, dir: &str, refs: &[RefEntry]| RepoEntry {
        repo_id: id.into(),
        host: "example.test".into(),
        clone_url: format!("https://{id}"),
        mirror_path: f.root.join(dir),
        hash_algo: HashAlgo::Sha1,
        default_branch: "refs/heads/main".into(),
        refs: refs.to_vec(),
    };
    let manifest = Manifest {
        format_version: 1,
        tier: "t".into(),
        repos: vec![
            repo(LIB, "lib.git", lib_refs),
            repo(SUP, "super.git", &f.sup_refs),
        ],
    };
    let owned = lanternfish_deps::default_parsers();
    let parsers: Vec<&dyn EcosystemParser> = owned.iter().map(|p| p.as_ref()).collect();
    let mut cache = ExtractCache::default();
    let mut corpus = lanternfish_deps::extract_corpus_with(
        &manifest,
        &[],
        &parsers,
        &Limits::DEFAULT,
        Some(&mut cache),
        |_| {},
    )
    .unwrap();
    let resolved = resolve::resolve(&mut corpus);
    let mut conn = Connection::open_in_memory().unwrap();
    store::write_conn(&mut conn, &corpus, &resolved, &[]).unwrap();
    let p = pins::compute(&manifest, &corpus);
    pins::write(&conn, &p).unwrap();
    conn
}

/// The superproject's gitlink edges as `vis` sees them, by submodule path.
fn edges(conn: &Connection, vis: &Visible) -> Vec<(String, serde_json::Value)> {
    let deps = query::dependencies(conn, SUP, &Filters::default(), vis).unwrap();
    let mut out: Vec<(String, serde_json::Value)> = deps
        .results
        .iter()
        .filter(|e| e.kind == "gitlink")
        .map(|e| {
            (
                e.submodule_path.clone().unwrap_or_default(),
                serde_json::to_value(e).unwrap(),
            )
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

fn pin_of<'a>(edges: &'a [(String, serde_json::Value)], path: &str) -> &'a serde_json::Value {
    let e = &edges.iter().find(|(p, _)| p == path).expect(path).1;
    &e["pin"]
}

fn refs_vis(f: &Fixture, lib_refs: &[&RefEntry]) -> Visible {
    let mut s: HashSet<(String, String)> = f
        .sup_refs
        .iter()
        .map(|r| (SUP.to_string(), r.name.clone()))
        .collect();
    s.extend(lib_refs.iter().map(|r| (LIB.to_string(), r.name.clone())));
    Visible::Refs(s)
}

#[test]
fn build_native_02_shape_maps_pins_to_tags() {
    let f = fixture("shape");
    let conn = graph(&f, &f.lib_refs);
    let e = edges(&conn, &Visible::All);
    assert_eq!(e.len(), f.pins.len(), "{e:#?}");

    let exact = pin_of(&e, "sub-exact");
    assert_eq!(exact["relation"], "exact_tag");
    assert_eq!(exact["exact_tag"], "refs/tags/v1.4.2");
    assert_eq!(exact["first_containing_tag"], "refs/tags/v1.4.2");
    assert_eq!(
        exact["containing_branches"],
        serde_json::json!(["refs/heads/main", "refs/heads/secret"])
    );
    // Linked to the publication version at the tag snapshot.
    let pubs = exact["tag_publications"].as_array().unwrap();
    assert_eq!(pubs.len(), 1, "{exact:#}");
    assert_eq!(pubs[0]["coordinate"], "maven:org.lib:lib");
    assert_eq!(pubs[0]["version"], "1.4.2");
    assert!(
        pubs[0]["cite"]
            .as_str()
            .unwrap()
            .starts_with("example.test/lib@refs/tags/v1.4.2:pom.xml")
    );

    let ahead = pin_of(&e, "sub-ahead");
    assert_eq!(ahead["relation"], "ancestor_tag");
    assert_eq!(ahead["ancestor_tag"], "refs/tags/v1.4.2");
    assert_eq!(ahead["distance"], 3);
    assert_eq!(ahead["first_containing_tag"], "refs/tags/v1.5.0");
    assert!(ahead.get("exact_tag").is_none());
    assert!(ahead.get("tag_publications").is_none());

    let orphan = pin_of(&e, "sub-orphan");
    assert_eq!(orphan["relation"], "untagged_commit");
    assert_eq!(
        orphan["containing_branches"],
        serde_json::json!(["refs/heads/orphan"])
    );
    assert!(orphan.get("first_containing_tag").is_none());

    let missing = pin_of(&e, "sub-missing");
    assert_eq!(missing["relation"], "commit_not_in_mirror");
    // Without ACL, a commit on a branch off v1.4.2 has its ancestor tag.
    let secret = pin_of(&e, "sub-secret");
    assert_eq!(secret["relation"], "ancestor_tag");
    assert_eq!(secret["ancestor_tag"], "refs/tags/v1.4.2");
    assert_eq!(secret["distance"], 1);

    // A restricted caller that sees every ref still cannot tell a missing
    // object from one only hidden refs reach: one answer for both.
    let all_refs: Vec<&RefEntry> = f.lib_refs.iter().collect();
    let e = edges(&conn, &refs_vis(&f, &all_refs));
    assert_eq!(pin_of(&e, "sub-missing")["relation"], "not_on_visible_refs");
    assert_eq!(pin_of(&e, "sub-exact")["relation"], "exact_tag");
}

/// Leak case 6: a commit reachable only from a hidden branch reads like one
/// whose branch is not in the manifest; a hidden exact tag gives the
/// visible nearest tag with its own distance, exactly as when the tag is
/// absent.
#[test]
fn hidden_refs_read_like_absent_refs() {
    let f = fixture("leak");
    let full = graph(&f, &f.lib_refs);
    for hide in ["refs/heads/secret", "refs/tags/v1.4.2", "refs/heads/orphan"] {
        let kept: Vec<RefEntry> = f
            .lib_refs
            .iter()
            .filter(|r| r.name != hide)
            .cloned()
            .collect();
        let without = graph(&f, &kept);
        let kept_refs: Vec<&RefEntry> = kept.iter().collect();
        let vis = refs_vis(&f, &kept_refs);
        let hidden = edges(&full, &vis);
        let absent = edges(&without, &vis);
        assert_eq!(hidden, absent, "hiding {hide}");
        let secret = pin_of(&hidden, "sub-secret");
        if hide == "refs/heads/secret" {
            // Visible tags are ancestors of the pin, but only the hidden
            // branch reaches it: nothing derived from its history shows.
            assert_eq!(secret["relation"], "not_on_visible_refs");
            assert!(secret.get("ancestor_tag").is_none(), "{secret:#}");
            assert!(secret.get("distance").is_none(), "{secret:#}");
        }
        if hide == "refs/tags/v1.4.2" {
            let exact = pin_of(&hidden, "sub-exact");
            assert_eq!(exact["relation"], "ancestor_tag");
            assert_eq!(exact["ancestor_tag"], "refs/tags/v1.4.0");
            assert_eq!(exact["distance"], 1);
            assert_eq!(exact["first_containing_tag"], "refs/tags/v1.5.0");
            assert_eq!(
                pin_of(&hidden, "sub-ahead")["ancestor_tag"],
                "refs/tags/v1.4.0"
            );
            assert_eq!(pin_of(&hidden, "sub-ahead")["distance"], 4);
        }
    }
    // A hidden target repo: the edge is an external submodule with no pin,
    // exactly as with the library outside the corpus.
    let vis = refs_vis(&f, &[]);
    for (_, e) in edges(&full, &vis) {
        assert!(e.get("pin").is_none(), "{e:#}");
        assert_eq!(e["resolution"]["kind"], "external");
    }
}

/// Near-miss: a graph built without pins answers `not_computed`, never a
/// guessed relation; and a commit id that is not hex never reaches git.
#[test]
fn without_pin_rows_the_answer_is_not_computed() {
    let f = fixture("nopins");
    let conn = graph(&f, &f.lib_refs);
    conn.execute("DELETE FROM meta WHERE key = 'bf_pins'", [])
        .unwrap();
    let e = edges(&conn, &Visible::All);
    for (_, v) in &e {
        assert_eq!(v["pin"]["relation"], "not_computed");
    }
    let g = lanternfish_core::GitRepo::open(f.root.join("lib.git")).unwrap();
    for bad in ["--all", "HEAD", &"g".repeat(40), &"AB".repeat(20)] {
        assert!(g.is_commit(bad).is_err(), "{bad}");
        assert!(g.is_ancestor(bad, bad).is_err(), "{bad}");
    }
}
