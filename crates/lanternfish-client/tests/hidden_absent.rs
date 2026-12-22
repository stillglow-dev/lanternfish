//! Hidden must equal absent (design `rg-client.md` §4.5, §9 case 6; OQ8).
//!
//! **A** serves the whole corpus; bob may not see `h/acme/secret` or
//! alpha's `feature-x`. **R** is an index of only what bob may see, under
//! a visibility that hides nothing: nothing in it can derive from a hidden
//! object (the `tests/leak.rs` A-against-R pattern in the server). For
//! every command line, bob's run on A and on R must give byte-identical
//! stdout, stderr and exit code, and the client must send the same request
//! sequence, once snapshot tokens and the server address are masked.
//!
//! Positive controls: alice sees the hidden objects on A, so the commands
//! do reach them, and bob's visible results are not empty.

mod support;

use std::sync::OnceLock;

use regex::Regex;
use support::*;

struct Servers {
    a: String,
    r: String,
}

fn spec() -> Vec<RepoSpec> {
    vec![
        (
            "h/acme/alpha",
            "main",
            vec![
                (
                    "main",
                    vec![
                        ("src/a.go", b"func Needle() {}\nshared line\n".to_vec()),
                        ("docs/readme.md", b"Needle in the docs\n".to_vec()),
                    ],
                ),
                (
                    "feature-x",
                    vec![(
                        "src/a.go",
                        b"func Needle() {}\nonly_on_feature_x Needle\n".to_vec(),
                    )],
                ),
            ],
        ),
        (
            "h/acme/beta",
            "main",
            vec![("main", vec![("b.go", b"Needle beta\n".to_vec())])],
        ),
        (
            "h/acme/secret",
            "main",
            vec![(
                "main",
                vec![("s.go", b"Needle in secret, only_in_secret\n".to_vec())],
            )],
        ),
    ]
}

fn servers() -> &'static Servers {
    static S: OnceLock<Servers> = OnceLock::new();
    S.get_or_init(|| {
        let dir = tmp();
        let full = make_corpus(&dir.path().join("a"), &spec());
        let visible = restrict(&full, |repo, r| {
            repo != "h/acme/secret" && !(repo == "h/acme/alpha" && r == "refs/heads/feature-x")
        });
        let snap_a = build_index(&full, &dir.path().join("idx-a"));
        let snap_r = build_index(&visible, &dir.path().join("idx-r"));
        let vis_a = visibility(serde_json::json!({"principals": {
            "alice": ["h/acme/*"],
            "bob": ["h/acme/*", "!h/acme/secret", "!h/acme/alpha@refs/heads/feature-x"],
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

/// Mask what legitimately differs between two servers: their address, and
/// snapshot and generation tokens.
fn mask(s: &str, base: &str) -> String {
    static TOK: OnceLock<Regex> = OnceLock::new();
    let tok = TOK.get_or_init(|| Regex::new(r"lf[sc]1\.[A-Za-z0-9_-]+|v1:[0-9a-f]+").unwrap());
    tok.replace_all(&s.replace(base, "<server>"), "<tok>")
        .into_owned()
}

fn masked(r: &Ran, base: &str) -> (i32, String, String, Vec<String>) {
    (
        r.code,
        mask(&r.out(), base),
        mask(&r.err(), base),
        r.requests
            .iter()
            .map(|(m, u, b)| mask(&format!("{m} {u} {b}"), base))
            .collect(),
    )
}

/// Bob on A and on R: identical. Returns the run on A.
fn same(args: &[&str], tty: bool) -> Ran {
    let s = servers();
    let a = lfrg(&s.a, BOB, tty, args);
    let r = lfrg(&s.r, BOB, tty, args);
    assert_eq!(
        masked(&a, &s.a),
        masked(&r, &s.r),
        "hidden != absent for {args:?} (tty {tty})"
    );
    a
}

#[test]
fn a_hidden_repo_answers_as_an_absent_one() {
    for args in [
        &["--repo", "h/acme/secret", "Needle"][..],
        &["-l", "--repo", "h/acme/secret", "Needle"],
        &["-c", "--repo", "h/acme/secret", "Needle"],
        &["--json", "--repo", "h/acme/secret", "Needle"],
        &["-q", "--repo", "h/acme/secret", "Needle"],
        &["--count-by-repo", "--repo", "h/acme/secret", "Needle"],
        &["--files", "--repo", "h/acme/secret"],
    ] {
        let a = same(args, false);
        assert_eq!(a.code, 2, "{args:?}: {}", a.err());
        // Nothing on stdout but --json's summary, which lists the skip.
        if args[0] == "--json" {
            assert!(a.out().contains("\"unknown_ref\""), "{}", a.out());
        } else {
            assert!(a.out.is_empty(), "{args:?}");
        }
    }
    // Mixed with a visible repo: its results print, and the hidden name
    // still exits 2, as an absent one does.
    let a = same(
        &["--repo", "h/acme/secret", "--repo", "h/acme/beta", "Needle"],
        false,
    );
    assert_eq!(a.code, 2, "{}", a.err());
    assert_eq!(a.out(), "h/acme/beta/b.go:Needle beta\n");
    // The same answer as a name that never existed (masked).
    let s = servers();
    let hidden = lfrg(&s.a, BOB, false, &["--repo", "h/acme/secret", "Needle"]);
    let nope = lfrg(&s.a, BOB, false, &["--repo", "h/acme/nopenope", "Needle"]);
    assert_eq!(
        hidden.err().replace("h/acme/secret", "N"),
        nope.err().replace("h/acme/nopenope", "N")
    );
    assert_eq!(hidden.code, nope.code);
    // Positive control: alice reaches it.
    let alice = lfrg(&s.a, ALICE, false, &["--repo", "h/acme/secret", "Needle"]);
    assert_eq!(alice.code, 0, "{}", alice.err());
    assert!(
        alice.out().contains("h/acme/secret/s.go"),
        "{}",
        alice.out()
    );
}

#[test]
fn a_hidden_ref_answers_as_an_absent_one() {
    for args in [
        &["--refs", "feature-x", "Needle"][..],
        &["--repo", "h/acme/alpha", "--refs", "feature-x", "Needle"],
        &["--refs", "refs/heads/feature-x", "Needle"],
        &["--refs", "feature-*", "Needle"],
        &["--refs", "main", "--refs", "feature-x", "Needle"],
        &["-q", "--refs", "feature-x", "Needle"],
    ] {
        let a = same(args, false);
        assert_eq!(a.code, 2, "{args:?}: {}", a.err());
    }
    let s = servers();
    let alice = lfrg(&s.a, ALICE, false, &["--refs", "feature-x", "Needle"]);
    assert_eq!(alice.code, 0, "{}", alice.err());
    assert!(
        alice.out().contains("refs/heads/feature-x"),
        "{}",
        alice.out()
    );
}

/// A `--refs` glob without a namespace is refused with what to send
/// instead, alike over a hidden branch, a visible one and none.
#[test]
fn a_bare_ref_glob_says_what_to_send_and_nothing_of_what_exists() {
    let want = "lfrg: invalid_ref: rule: glob_needs_namespace (start the glob with its \
                namespace (after the `!`, if any): `refs/**` is every visible branch and tag, \
                `refs/heads/...` or `refs/tags/...` is one kind, e.g. `refs/heads/release-*`)\n";
    for glob in ["*", "feature-*", "mai*", "nosuchref-*", "!feature-x"] {
        let a = same(&["--refs", glob, "Needle"], false);
        assert_eq!((a.code, a.err().as_str()), (2, want), "{glob}");
        assert!(a.out.is_empty(), "{glob}: {}", a.out());
    }
    for glob in ["refs/**", "refs/heads/*"] {
        let a = same(&["--refs", glob, "Needle"], false);
        assert_eq!(a.code, 0, "{glob}: {}", a.err());
    }
}

#[test]
fn searches_over_hidden_content_answer_as_over_absent_content() {
    for (args, code) in [
        (&["Needle"][..], 0),
        (&["--all-refs", "Needle"], 0),
        (&["--all-refs", "only_on_feature_x"], 1),
        (&["only_in_secret"], 1),
        (&["-l", "--all-refs", "Needle"], 0),
        (&["-c", "--all-refs", "Needle"], 0),
        (&["--count-by-repo", "--all-refs", "Needle"], 0),
        (&["--json", "--all-refs", "Needle"], 0),
        (&["-q", "Needle"], 0),
        (&["-q", "only_in_secret"], 1),
        (&["--why", "--all-refs", "Needle"], 0),
        (&["-g", "*.go", "--all-refs", "Needle"], 0),
        (&["-g", "!docs", "Needle"], 0),
        (&["-w", "-i", "needle"], 0),
        (&["-C", "1", "Needle"], 0),
        (&["--files"], 0),
        (&["--files", "--all-refs", "-g", "*.go"], 0),
    ] {
        let a = same(args, false);
        assert_eq!(a.code, code, "{args:?}: {}", a.err());
    }
    // On a terminal too (headings, colour).
    let a = same(&["--all-refs", "Needle"], true);
    assert_eq!(a.code, 0);
    // Positive controls: bob's visible results are there, and alice's
    // include what bob's lack.
    let bob = lfrg(&servers().a, BOB, false, &["--all-refs", "Needle"]);
    assert!(
        bob.out().contains("h/acme/beta@refs/heads/main:b.go"),
        "{}",
        bob.out()
    );
    assert!(!bob.out().contains("secret"), "{}", bob.out());
    let alice = lfrg(&servers().a, ALICE, false, &["--all-refs", "Needle"]);
    assert!(alice.out().contains("h/acme/secret@refs/heads/main:s.go"));
    assert!(alice.out().contains("only_on_feature_x"));
}

/// R99: a positional `REPO/PATH` is also read as a repository scope. On
/// a hidden repository that reading answers as on an absent one.
#[test]
fn a_positional_naming_a_hidden_repo_answers_as_an_absent_one() {
    for (args, code) in [
        (&["Needle", "acme/secret"][..], 1),
        (&["Needle", "h/acme/secret"], 1),
        (&["Needle", "acme/secret/s.go"], 1),
        (&["only_in_secret", "acme/secret"], 1),
        (&["-l", "Needle", "acme/secret"], 1),
        (&["--count-by-repo", "Needle", "acme/secret"], 1),
        (&["--json", "Needle", "acme/secret"], 1),
        (&["--json=envelope", "Needle", "acme/secret"], 1),
        (&["-q", "Needle", "acme/secret"], 1),
        (&["--why", "Needle", "acme/secret"], 1),
        (&["--files", "acme/secret"], 1),
        (&["Needle", "acme/secret", "acme/beta"], 0),
        (&["--all-refs", "Needle", "acme/alpha"], 0),
    ] {
        let a = same(args, false);
        assert_eq!(a.code, code, "{args:?}: {}", a.err());
    }
    // Bob's beta rows come through leg B; alice reaches the secret one.
    let s = servers();
    let bob = lfrg(&s.a, BOB, false, &["Needle", "acme/beta"]);
    assert_eq!(bob.out(), "h/acme/beta/b.go:Needle beta\n");
    let alice = lfrg(&s.a, ALICE, false, &["Needle", "acme/secret"]);
    assert_eq!(alice.code, 0, "{}", alice.err());
    assert_eq!(
        alice.out(),
        "h/acme/secret/s.go:Needle in secret, only_in_secret\n"
    );
}
