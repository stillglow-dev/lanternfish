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
    graph_of(f, &[(LIB, "https://example.test/lib", "lib.git", lib_refs)])
}

/// A library: its repo id, clone URL, mirror and manifest refs.
type Lib<'a> = (&'a str, &'a str, &'a str, &'a [RefEntry]);

/// The manifest of the superproject and these libraries.
fn manifest_of(f: &Fixture, libs: &[Lib<'_>]) -> Manifest {
    let repo = |id: &str, url: &str, dir: &str, refs: &[RefEntry]| RepoEntry {
        repo_id: id.into(),
        host: "example.test".into(),
        clone_url: url.into(),
        mirror_path: f.root.join(dir),
        hash_algo: HashAlgo::Sha1,
        default_branch: "refs/heads/main".into(),
        refs: refs.to_vec(),
    };
    Manifest {
        format_version: 1,
        tier: "t".into(),
        repos: {
            let mut repos: Vec<RepoEntry> = libs
                .iter()
                .map(|(id, url, dir, refs)| repo(id, url, dir, refs))
                .collect();
            let url = format!("https://{SUP}");
            repos.push(repo(SUP, &url, "super.git", &f.sup_refs));
            repos.sort_by(|a, b| a.repo_id.cmp(&b.repo_id));
            repos
        },
    }
}

/// The graph of the superproject and these libraries.
fn graph_of(f: &Fixture, libs: &[Lib<'_>]) -> Connection {
    let manifest = manifest_of(f, libs);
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
    pins::write(&conn, &manifest, &corpus).unwrap();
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

/// Two repositories have the clone URL that the submodules name. A caller who
/// sees one of them reads the pins of that one, from its own refs, as if there
/// were no other; who sees both is told both, and no pin.
#[test]
fn a_pin_is_read_against_the_repository_that_is_seen() {
    let f = fixture("urls");
    let url = "https://example.test/lib";
    // The copy has other refs, and lacks some of the pinned commits.
    let copy = f.root.join("copy.git");
    init(&copy);
    let first = pom(&copy, "1.4.0");
    let first = commit(&copy, 0, &[("100644", "pom.xml", &first)], None);
    let c1 = pom(&copy, "1.4.2");
    let c1 = commit(&copy, 1, &[("100644", "pom.xml", &c1)], Some(&first));
    assert!(
        f.pins.contains(&("sub-exact", c1.clone())),
        "the same commit"
    );
    let own = [
        entry(&copy, "refs/heads/main", &c1),
        entry(&copy, "refs/tags/v7.0.0", &c1),
    ];
    // The copy stands before the library and the superproject, or after them.
    for id in ["a.test/copy", "z.test/copy"] {
        let libs: [Lib<'_>; 2] = [
            (LIB, url, "lib.git", &f.lib_refs),
            (id, "ssh://git@example.test:7999/lib.git", "copy.git", &own),
        ];
        let full = graph_of(&f, &libs);
        for seen in [&[0usize, 1][..], &[0], &[1], &[]] {
            let kept: Vec<Lib<'_>> = seen.iter().map(|&i| libs[i]).collect();
            let mut refs: HashSet<(String, String)> = HashSet::new();
            refs.extend(f.sup_refs.iter().map(|r| (SUP.into(), r.name.clone())));
            for (id, _, _, of) in &kept {
                refs.extend(of.iter().map(|r| (id.to_string(), r.name.clone())));
            }
            let vis = Visible::Refs(refs);
            let hidden = edges(&full, &vis);
            assert_eq!(hidden.len(), f.pins.len());
            assert_eq!(hidden, edges(&graph_of(&f, &kept), &vis), "{id} {seen:?}");
            let exact = pin_of(&hidden, "sub-exact");
            let kind = ["external", "cross-repo", "ambiguous"][seen.len()];
            assert_eq!(hidden[0].1["resolution"]["kind"], kind);
            match seen {
                [0] => assert_eq!(exact["exact_tag"], "refs/tags/v1.4.2"),
                [1] => {
                    assert_eq!(exact["exact_tag"], "refs/tags/v7.0.0");
                    let ahead = pin_of(&hidden, "sub-ahead");
                    assert_eq!(ahead["relation"], "not_on_visible_refs");
                }
                _ => assert!(exact.is_null(), "{exact:#}"),
            }
        }
        // Each commit once for each repository, however many rows pin it.
        let pairs: i64 = full
            .query_row("SELECT COUNT(*) FROM bf_pin", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pairs as usize, 2 * f.pins.len());
        for (id, want) in [(LIB, "in_mirror"), (id, "commit_not_in_mirror")] {
            let ahead = &f.pins.iter().find(|p| p.0 == "sub-ahead").unwrap().1;
            let sql = "SELECT state FROM bf_pin WHERE target_repo_id = ?1 AND commit_id = ?2";
            let state: String = full.query_row(sql, [id, ahead], |r| r.get(0)).unwrap();
            assert_eq!(state, want, "{id}");
        }
    }
}

/// A library of `len` commits in a row, with a branch and three tags, and a
/// superproject that pins the last `pins` of them.
fn long_fixture(tag: &str, len: usize, pins: usize) -> Fixture {
    let root = std::env::temp_dir().join(format!("lf-pins-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let lib = root.join("lib.git");
    init(&lib);
    let mut row: Vec<String> = Vec::new();
    for n in 0..len {
        let parent = row.last().map(String::as_str);
        row.push(commit(&lib, n as u32, &[], parent));
    }
    let lib_refs = vec![
        entry(&lib, "refs/heads/main", &row[len - 1]),
        entry(&lib, "refs/tags/v1", &row[len - 15]),
        entry(&lib, "refs/tags/v2", &row[len - 10]),
        entry(&lib, "refs/tags/v3", &row[len - 5]),
    ];
    let paths: Vec<String> = (0..pins).map(|n| format!("s{n:02}")).collect();
    let sup = root.join("super.git");
    init(&sup);
    let gm: String = paths
        .iter()
        .map(|p| {
            format!("[submodule \"{p}\"]\n\tpath = {p}\n\turl = https://example.test/lib.git\n")
        })
        .collect();
    let gm = blob(&sup, &gm);
    let mut files = vec![("100644", ".gitmodules", gm.as_str())];
    let pinned = paths.iter().zip(&row[len - pins..]);
    files.extend(pinned.map(|(p, c)| ("160000", p.as_str(), c.as_str())));
    let s0 = commit(&sup, 0, &files, None);
    let sup_refs = vec![entry(&sup, "refs/heads/main", &s0)];
    Fixture {
        root,
        lib_refs,
        sup_refs,
        pins: Vec::new(),
    }
}

/// The stored pins of a graph, a line each.
fn rows(conn: &Connection) -> Vec<String> {
    let sql = "SELECT p.target_repo_id || ' ' || p.commit_id || ' ' || p.state || ' '
                      || COALESCE(r.ref_name || ' ' || r.relation || ' '
                                  || COALESCE(r.distance, '-'), '-')
                 FROM bf_pin p LEFT JOIN bf_pin_ref r USING (target_repo_id, commit_id)
                ORDER BY 1";
    let mut st = conn.prepare(sql).unwrap();
    let rows = st.query_map([], |r| r.get(0)).unwrap();
    rows.collect::<rusqlite::Result<_>>().unwrap()
}

/// Builds the graph of `copies` repositories of one clone URL as a program of
/// its own, with a git that writes down each start and, where it reads a
/// history, goes on as `history` says. Gives the stored pins and the starts.
fn build_with(f: &Fixture, copies: usize, history: &str) -> (Vec<String>, Vec<String>) {
    use std::os::unix::fs::PermissionsExt;
    let ids: Vec<String> = (0..copies).map(|n| format!("copy{n}.test/lib")).collect();
    let libs: Vec<Lib<'_>> = ids
        .iter()
        .map(|id| {
            let url = "https://example.test/lib";
            (id.as_str(), url, "lib.git", f.lib_refs.as_slice())
        })
        .collect();
    let manifest = f.root.join("manifest.json");
    let json = serde_json::to_string(&manifest_of(f, &libs)).unwrap();
    std::fs::write(&manifest, json).unwrap();
    let (log, script) = (f.root.join("starts"), f.root.join("git"));
    let _ = std::fs::remove_file(&log);
    let text = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\ngit='{}'\ncase \"$*\" in *' rev-list --parents '*) {history};; esac\nexec \"$git\" \"$@\"\n",
        log.display(),
        lanternfish_core::git::git_binary().display()
    );
    // Copied by another process: a file that this one had open for writing could
    // still be so in a child of another test, and then it cannot be started.
    let draft = f.root.join("git.draft");
    std::fs::write(&draft, text).unwrap();
    std::fs::set_permissions(&draft, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cp = std::process::Command::new("cp")
        .arg(&draft)
        .arg(&script)
        .status();
    assert!(cp.unwrap().success());
    let out = f.root.join("graph.db");
    let _ = std::fs::remove_file(&out);
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_lanternfish-deps"))
        .env("LANTERNFISH_GIT", &script)
        .arg("build")
        .arg("--manifest")
        .arg(&manifest)
        .arg("--out")
        .arg(&out)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let graph = Connection::open(&out).unwrap();
    let log = std::fs::read_to_string(&log).unwrap();
    (rows(&graph), log.lines().map(str::to_string).collect())
}

/// How often `starts` has the git command `what`.
fn of(starts: &[String], what: &str) -> usize {
    starts.iter().filter(|l| l.contains(what)).count()
}

/// How often a build starts git does not depend on the number of pins, and for
/// each repository of the clone URL the history is read once.
#[test]
fn a_build_starts_git_as_often_for_many_pins_as_for_few() {
    for copies in [1, 3] {
        let build = |tag: &str, pins: usize| {
            let (rows, starts) = build_with(&long_fixture(tag, 40, pins), copies, ":");
            // Main contains every pin, and each tag is before, at or after it.
            assert_eq!(rows.len(), 4 * pins * copies);
            starts
        };
        let (few, many) = (build("few", 6), build("many", 30));
        assert_eq!(few.len(), many.len(), "{copies} repositories");
        assert_eq!(of(&many, " rev-list --parents "), copies);
        // Nothing is asked for a pair. (Reading the repositories themselves
        // starts a `rev-list` for each, for something else.)
        let by_pair = (of(&many, " merge-base "), of(&many, " rev-list --count "));
        assert_eq!(by_pair, (0, 0));
    }
}

/// Of a history that git does not end well nothing is used, whether all of it
/// came or not, nor of one that lacks lines: git is asked about each pair, and
/// what is stored is the same.
#[test]
fn a_history_that_breaks_off_is_not_used() {
    let f = long_fixture("broken", 40, 20);
    let (whole, starts) = build_with(&f, 1, ":");
    assert_eq!((whole.len(), of(&starts, " merge-base ")), (80, 0));
    for history in [
        "\"$git\" \"$@\"; exit 1",
        "\"$git\" \"$@\" | /usr/bin/head -n 20; exit 1",
        "\"$git\" \"$@\" | /usr/bin/head -n 20; exit 0",
        "\"$git\" \"$@\" | /usr/bin/head -c 1000; kill -9 $$",
        "exit 0",
    ] {
        let (rows, starts) = build_with(&f, 1, history);
        assert_eq!(rows, whole, "{history}");
        assert!(of(&starts, " merge-base ") > 0, "{history}");
    }
}

/// A commit that is missing far behind the pins and the refs changes nothing of
/// what is stored: no pair of them needs it.
#[test]
fn a_gap_behind_the_pins_changes_nothing() {
    let f = long_fixture("gap", 60, 20);
    let whole = rows(&graph(&f, &f.lib_refs));
    assert_eq!(whole.len(), 80);
    let first = git(
        &f.root.join("lib.git"),
        0,
        &["rev-list", "--max-parents=0", &f.lib_refs[0].commit],
        b"",
    );
    let (dir, file) = first.split_at(2);
    std::fs::remove_file(f.root.join("lib.git/objects").join(dir).join(file)).unwrap();
    let repo = lanternfish_core::GitRepo::open(f.root.join("lib.git")).unwrap();
    assert!(!repo.is_commit(&first).unwrap());
    let tip = f.lib_refs[0].commit.as_str();
    assert!(repo.history(&[tip]).is_err(), "it cannot be read whole");
    assert_eq!(rows(&graph(&f, &f.lib_refs)), whole);
}
