//! R107: a file at a non-UTF-8 path is never content-indexed and cannot
//! be named in an answer. When its content matches, `lfrg` must not exit
//! 1 ("no match, complete"): the server discloses a `non_utf8_path` skip
//! and the client exits 3. A non-matching such file changes nothing. For
//! a repo the caller cannot see, the run equals one on an index without
//! it (hidden equals absent).

mod support;

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use lanternfish_core::{HashAlgo, Manifest, RefEntry, RepoEntry};
use support::*;

struct Servers {
    a: String,
    r: String,
}

/// One bare mirror with one `main` commit holding `files` (raw paths).
fn mirror(root: &Path, id: &str, files: &[(&[u8], &[u8])]) -> RepoEntry {
    let name = id.replace('/', "_");
    let work = root.join("work").join(&name);
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q"]);
    // Plumbing: a non-UTF-8 name cannot be a file on every filesystem
    // (APFS refuses one), but it can be a tree entry.
    for (path, body) in files {
        let blob = work.join("blob.tmp");
        std::fs::write(&blob, body).unwrap();
        let oid = git(&work, &["hash-object", "-w", blob.to_str().unwrap()]);
        std::fs::remove_file(&blob).unwrap();
        let mut info = format!("100644 {oid}\t").into_bytes();
        info.extend_from_slice(path);
        info.push(b'\n');
        let mut child = Command::new("git")
            .current_dir(&work)
            .args(["update-index", "--add", "--index-info"])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("HOME", &work)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&info).unwrap();
        assert!(child.wait().unwrap().success());
    }
    git(&work, &["commit", "-qm", "main"]);
    let m = root.join(format!("{name}.git"));
    git(
        root,
        &[
            "clone",
            "-q",
            "--mirror",
            work.to_str().unwrap(),
            m.to_str().unwrap(),
        ],
    );
    RepoEntry {
        repo_id: id.to_string(),
        host: "h".into(),
        clone_url: format!("https://h.invalid/{name}.git"),
        mirror_path: m.clone(),
        hash_algo: HashAlgo::default(),
        default_branch: "refs/heads/main".into(),
        refs: vec![RefEntry {
            commit: git(&m, &["rev-parse", "refs/heads/main"]),
            root_tree: git(&m, &["rev-parse", "refs/heads/main^{tree}"]),
            name: "refs/heads/main".into(),
        }],
    }
}

fn servers() -> &'static Servers {
    static S: OnceLock<Servers> = OnceLock::new();
    S.get_or_init(|| {
        let dir = tmp();
        let root = dir.path().join("a");
        let alpha = mirror(
            &root,
            "h/acme/alpha",
            &[
                (b"src/a.go", b"func Needle() {}\n"),
                (b"bad-\xff.txt", b"Needle only_in_bad\n"),
            ],
        );
        let secret = mirror(
            &root,
            "h/acme/secret",
            &[
                (b"s.go", b"Needle in secret\n"),
                (b"bad-\xfe.txt", b"Needle only_in_secret_bad\n"),
            ],
        );
        let full = Manifest {
            format_version: 1,
            tier: "client".into(),
            repos: vec![alpha, secret],
        };
        full.validate().unwrap();
        let visible = restrict(&full, |repo, _| repo != "h/acme/secret");
        let snap_a = build_index(&full, &dir.path().join("idx-a"));
        let snap_r = build_index(&visible, &dir.path().join("idx-r"));
        let vis_a = visibility(serde_json::json!({"principals": {
            "alice": ["h/acme/*"],
            "bob": ["h/acme/*", "!h/acme/secret"],
        }}));
        let vis_r = visibility(serde_json::json!({"principals": {
            "alice": ["h/acme/*"],
            "bob": ["h/acme/*"],
        }}));
        let a = serve(core(&snap_a, vis_a), Default::default());
        let r = serve(core(&snap_r, vis_r), Default::default());
        till_exit(dir);
        Servers { a, r }
    })
}

#[test]
fn a_matching_non_utf8_path_exits_3_never_1() {
    let s = servers();
    for args in [
        &["only_in_bad"][..],
        &["--repo", "h/acme/alpha", "only_in_bad"],
        &["-l", "only_in_bad"],
        &["-c", "only_in_bad"],
        &["Needle"],
    ] {
        let r = lfrg(&s.a, ALICE, false, args);
        assert_eq!(r.code, 3, "{args:?}: {}", r.err());
        assert!(r.err().contains("non_utf8_path"), "{args:?}: {}", r.err());
    }
    // A query the file does not match: complete as before.
    let r = lfrg(&s.a, ALICE, false, &["--repo", "h/acme/alpha", "func"]);
    assert_eq!(r.code, 0, "{}", r.err());
    let r = lfrg(
        &s.a,
        ALICE,
        false,
        &["--repo", "h/acme/alpha", "nothing_matches_this"],
    );
    assert_eq!(r.code, 1, "{}", r.err());
}

#[test]
fn a_hidden_non_utf8_path_answers_as_an_absent_one() {
    let s = servers();
    for args in [
        &["only_in_secret_bad"][..],
        &["Needle"],
        &["-l", "Needle"],
        &["--json", "Needle"],
        &["only_in_bad"],
    ] {
        let a = lfrg(&s.a, BOB, false, args);
        let r = lfrg(&s.r, BOB, false, args);
        let mask = |x: &str, base: &str| {
            regex::Regex::new(r"lf[sc]1\.[A-Za-z0-9_-]+|v1:[0-9a-f]+")
                .unwrap()
                .replace_all(&x.replace(base, "<server>"), "<tok>")
                .into_owned()
        };
        assert_eq!(a.code, r.code, "{args:?}");
        assert_eq!(mask(&a.out(), &s.a), mask(&r.out(), &s.r), "{args:?}");
        assert_eq!(mask(&a.err(), &s.a), mask(&r.err(), &s.r), "{args:?}");
        assert!(!a.err().contains("secret"), "{args:?}: {}", a.err());
    }
    // bob's own visible file still counts.
    assert_eq!(lfrg(&s.a, BOB, false, &["only_in_bad"]).code, 3);
    // alice sees the hidden one (positive control).
    let r = lfrg(&s.a, ALICE, false, &["only_in_secret_bad"]);
    assert_eq!(r.code, 3, "{}", r.err());
}
