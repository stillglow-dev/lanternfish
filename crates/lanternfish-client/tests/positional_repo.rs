//! R99: a positional `REPO/PATH` (design `rg-client.md` §4.1a). A
//! positional containing `/` is searched both as a path inside every
//! repository (leg A, as before) and as a repository scope where its
//! leading segments name one (leg B); the rows are the union.
//!
//! **A** serves the whole corpus; bob may not see `h/fixtures/alpha-fork`
//! or `h/fixtures/shadow`. **R** is an index of only what bob may see,
//! under a visibility that hides nothing. For every command line, bob's
//! run on A and on R must give byte-identical stdout, stderr and exit
//! code, and the same request sequence (masked): leg B must not make a
//! hidden repository distinguishable from an absent one.

mod support;

use std::sync::OnceLock;

use regex::Regex;
use support::*;

struct Servers {
    a: String,
    r: String,
}

const NOTE: &str = "lfrg: note: positional paths are paths inside each repository; choose repositories with --repo\n";

fn spec() -> Vec<RepoSpec> {
    let one = |path: &'static str, body: &'static [u8]| vec![("main", vec![(path, body.to_vec())])];
    vec![
        (
            "h/fixtures/alpha",
            "main",
            one("src/a.go", b"func NewHttpClient() {}\n"),
        ),
        (
            "h/fixtures/alpha-fork",
            "main",
            vec![(
                "main",
                vec![
                    ("src/a.go", b"func NewHttpClient() {}\n".to_vec()),
                    ("src/b.go", b"x := NewHttpClient()\n".to_vec()),
                ],
            )],
        ),
        // `acme/dup` names both: ambiguous for everyone.
        ("h/acme/dup", "main", one("d.go", b"NewHttpClient dup h\n")),
        ("g/acme/dup", "main", one("d.go", b"NewHttpClient dup g\n")),
        // `fixtures/shadow` names both for alice, only g's for bob.
        (
            "h/fixtures/shadow",
            "main",
            one("s.go", b"NewHttpClient shadow h\n"),
        ),
        (
            "g/fixtures/shadow",
            "main",
            one("s.go", b"NewHttpClient shadow g\n"),
        ),
    ]
}

const HIDDEN: [&str; 2] = ["h/fixtures/alpha-fork", "h/fixtures/shadow"];

fn servers() -> &'static Servers {
    static S: OnceLock<Servers> = OnceLock::new();
    S.get_or_init(|| {
        let dir = tmp();
        let full = make_corpus(&dir.path().join("a"), &spec());
        let visible = restrict(&full, |repo, _| !HIDDEN.contains(&repo));
        let snap_a = build_index(&full, &dir.path().join("idx-a"));
        let snap_r = build_index(&visible, &dir.path().join("idx-r"));
        let all: Vec<&str> = spec().iter().map(|s| s.0).collect();
        let bob: Vec<&str> = all
            .iter()
            .copied()
            .filter(|r| !HIDDEN.contains(r))
            .collect();
        let vis_a = visibility(serde_json::json!({"principals": {"alice": all, "bob": bob}}));
        let vis_r = visibility(serde_json::json!({"principals": {"alice": bob, "bob": bob}}));
        let a = serve(core(&snap_a, vis_a), Default::default());
        let r = serve(core(&snap_r, vis_r), Default::default());
        till_exit(dir);
        Servers { a, r }
    })
}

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
fn a_positional_naming_a_repository_finds_its_rows() {
    let s = servers();
    let a = lfrg(
        &s.a,
        ALICE,
        false,
        &["NewHttpClient", "fixtures/alpha-fork"],
    );
    assert_eq!(a.code, 0, "{}", a.err());
    assert_eq!(
        a.out(),
        "h/fixtures/alpha-fork/src/a.go:func NewHttpClient() {}\n\
         h/fixtures/alpha-fork/src/b.go:x := NewHttpClient()\n"
    );
    assert!(a.err().starts_with("lfrg: complete"), "{}", a.err());
    // REPO/PATH: the rest is a path in that repository.
    let a = lfrg(
        &s.a,
        ALICE,
        false,
        &["NewHttpClient", "fixtures/alpha-fork/src/b.go"],
    );
    assert_eq!(a.code, 0, "{}", a.err());
    assert_eq!(
        a.out(),
        "h/fixtures/alpha-fork/src/b.go:x := NewHttpClient()\n"
    );
    // The full id works too, and so do the other row forms.
    let a = lfrg(
        &s.a,
        ALICE,
        false,
        &["-l", "NewHttpClient", "h/fixtures/alpha-fork"],
    );
    assert_eq!(a.code, 0, "{}", a.err());
    assert_eq!(
        a.out(),
        "h/fixtures/alpha-fork/src/a.go\nh/fixtures/alpha-fork/src/b.go\n"
    );
    let a = lfrg(&s.a, ALICE, false, &["--files", "fixtures/alpha-fork"]);
    assert_eq!(a.code, 0, "{}", a.err());
    assert_eq!(
        a.out(),
        "h/fixtures/alpha-fork/src/a.go\nh/fixtures/alpha-fork/src/b.go\n"
    );
    let a = lfrg(
        &s.a,
        ALICE,
        false,
        &["-q", "NewHttpClient", "fixtures/alpha-fork"],
    );
    assert_eq!(a.code, 0, "{}", a.err());
}

#[test]
fn rows_found_both_ways_print_once() {
    let s = servers();
    // Two positionals naming one repository and a path inside it.
    let a = lfrg(
        &s.a,
        ALICE,
        false,
        &[
            "NewHttpClient",
            "fixtures/alpha-fork",
            "fixtures/alpha-fork/src",
        ],
    );
    assert_eq!(a.code, 0, "{}", a.err());
    assert_eq!(
        a.out(),
        "h/fixtures/alpha-fork/src/a.go:func NewHttpClient() {}\n\
         h/fixtures/alpha-fork/src/b.go:x := NewHttpClient()\n"
    );
    let a = lfrg(
        &s.a,
        ALICE,
        false,
        &[
            "-c",
            "NewHttpClient",
            "fixtures/alpha-fork",
            "h/fixtures/alpha-fork",
        ],
    );
    assert_eq!(a.code, 0, "{}", a.err());
    assert_eq!(
        a.out(),
        "h/fixtures/alpha-fork/src/a.go:1\nh/fixtures/alpha-fork/src/b.go:1\n"
    );
}

#[test]
fn a_hidden_repository_named_by_a_positional_answers_as_an_absent_one() {
    for args in [
        &["NewHttpClient", "fixtures/alpha-fork"][..],
        &["NewHttpClient", "h/fixtures/alpha-fork"],
        &["NewHttpClient", "fixtures/alpha-fork/src"],
        &["NewHttpClient", "fixtures/alpha-fork/src/a.go"],
        &["-l", "NewHttpClient", "fixtures/alpha-fork"],
        &["-c", "NewHttpClient", "fixtures/alpha-fork"],
        &["--count-by-repo", "NewHttpClient", "fixtures/alpha-fork"],
        &["--json", "NewHttpClient", "fixtures/alpha-fork"],
        &["--json=envelope", "NewHttpClient", "fixtures/alpha-fork"],
        &["-q", "NewHttpClient", "fixtures/alpha-fork"],
        &["--why", "NewHttpClient", "fixtures/alpha-fork"],
        &["--files", "fixtures/alpha-fork"],
        &["NewHttpClient", "fixtures/alpha-fork", "fixtures/alpha"],
    ] {
        let a = same(args, false);
        let want = if args.contains(&"fixtures/alpha") {
            0
        } else {
            1
        };
        assert_eq!(a.code, want, "{args:?}: {}", a.err());
        if want == 1 && args[0] != "--json" && args[0] != "--json=envelope" {
            assert!(a.out.is_empty(), "{args:?}: {}", a.out());
        }
    }
    // The ambiguity a hidden repository would add is not there for bob:
    // `fixtures/shadow` is g's alone, on A as on R.
    for tty in [false, true] {
        let a = same(&["NewHttpClient", "fixtures/shadow"], tty);
        assert_eq!(a.code, 0, "{}", a.err());
        assert!(a.out().contains("shadow g"), "{}", a.out());
        assert!(!a.out().contains("shadow h"), "{}", a.out());
    }
    // A name that never existed answers the same (masked).
    let s = servers();
    let hidden = lfrg(&s.a, BOB, false, &["NewHttpClient", "fixtures/alpha-fork"]);
    let nope = lfrg(&s.a, BOB, false, &["NewHttpClient", "fixtures/nope-fork"]);
    assert_eq!(mask(&hidden.err(), &s.a), mask(&nope.err(), &s.a));
    assert_eq!(hidden.code, nope.code);
}

#[test]
fn an_ambiguous_shorthand_is_a_shortfall() {
    let s = servers();
    for (who, args) in [
        (BOB, &["NewHttpClient", "acme/dup"][..]),
        (ALICE, &["NewHttpClient", "acme/dup"]),
        (ALICE, &["NewHttpClient", "fixtures/shadow"]),
        (ALICE, &["-l", "NewHttpClient", "acme/dup/d.go"]),
    ] {
        let r = lfrg(&s.a, who, false, args);
        assert_eq!(r.code, 3, "{args:?}: {}", r.err());
        let err = r.err();
        assert!(
            err.contains("names more than one repository; pass the full id with --repo"),
            "{err}"
        );
        let last = err.lines().last().unwrap();
        assert!(last.starts_with("lfrg: INCOMPLETE (exit 3):"), "{err}");
        assert!(last.contains("1 ambiguous repository shorthand"), "{err}");
    }
}

#[test]
fn positional_paths_with_no_rows_print_a_fixed_note() {
    let s = servers();
    for args in [
        &["NewHttpClient", "fixtures/alpha-fork"][..],
        &["NewHttpClient", "nowhere"],
        &["NoSuchThing", "src"],
    ] {
        let r = lfrg(&s.a, BOB, false, args);
        assert_eq!(r.code, 1, "{args:?}: {}", r.err());
        assert!(r.err().starts_with(NOTE), "{args:?}: {}", r.err());
        // The footer stays the last line.
        assert!(
            r.err()
                .lines()
                .last()
                .unwrap()
                .starts_with("lfrg: complete")
        );
    }
    // Not without positionals, not with rows, not under -q.
    for args in [
        &["NoSuchThing"][..],
        &["NewHttpClient", "src"],
        &["-q", "NoSuchThing", "src"],
    ] {
        let r = lfrg(&s.a, BOB, false, args);
        assert!(
            !r.err().contains("note: positional"),
            "{args:?}: {}",
            r.err()
        );
    }
}

#[test]
fn repo_given_means_no_repository_reading() {
    let s = servers();
    let r = lfrg(
        &s.a,
        ALICE,
        false,
        &[
            "--repo",
            "h/fixtures/alpha",
            "NewHttpClient",
            "fixtures/alpha-fork",
        ],
    );
    assert_eq!(r.code, 1, "{}", r.err());
    assert_eq!(r.requests.len(), 1, "{:?}", r.requests);
}

/// R122 review: a real `unknown_ref` (a `--refs` name no visible repository
/// has) beside a positional candidate is never dropped as leg B's noise:
/// the run never exits 1 ("searched, no match"). OQ8 makes it exit 2,
/// as without the positional, and the name is reported.
#[test]
fn a_real_unknown_ref_beside_a_candidate_is_never_a_clean_no_match() {
    let s = servers();
    for positional in ["fixtures/alpha-fork", "fixtures/alpha", "nowhere"] {
        let with = lfrg(
            &s.a,
            BOB,
            false,
            &["--refs", "refs/heads/nosuch", "NewHttpClient", positional],
        );
        let without = lfrg(
            &s.a,
            BOB,
            false,
            &["--refs", "refs/heads/nosuch", "NewHttpClient"],
        );
        assert_eq!(with.code, 2, "{positional}: {}", with.err());
        assert_eq!(with.code, without.code, "{positional}");
        assert!(
            with.err()
                .contains("nothing visible matches `refs/heads/nosuch`"),
            "{positional}: {}",
            with.err()
        );
        assert!(
            !with
                .err()
                .lines()
                .last()
                .unwrap_or("")
                .starts_with("lfrg: complete"),
            "{positional}: {}",
            with.err()
        );
    }
}
