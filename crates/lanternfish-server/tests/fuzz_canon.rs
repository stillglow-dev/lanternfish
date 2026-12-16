//! Seeded property tests for `canon` (strategy P5, design §4): the argument
//! canonicalizers are the front door of the leak analysis, so they get
//! differential oracles written independently from the documented rules.
//!
//! `LANTERNFISH_FUZZ_CASES` (default 100000 per property) and
//! `LANTERNFISH_FUZZ_SEED` control the run; a failure prints both.

#[path = "support/fuzz.rs"]
mod fuzz;

use fuzz::{Rand, adversarial, input, mutate, run, valid_path};
use lanternfish_server::canon::{self, CanonError, RefArg};
use lanternfish_server::error::ErrorCode;
use rand::Rng;

// ------------------------------------------------------------- oracles

fn oracle_path(s: &str) -> bool {
    if s.is_empty() || s.len() > 4096 {
        return false;
    }
    if s.chars()
        .any(|c| (c as u32) < 0x20 || c == '\u{7f}' || c == '\\')
    {
        return false;
    }
    s.split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != ".." && seg.len() <= 255)
}

fn oracle_repo(s: &str) -> bool {
    if s.is_empty() || s.len() > 1024 {
        return false;
    }
    if s.chars()
        .any(|c| (c as u32) < 0x20 || c == '\u{7f}' || c == '\\' || c.is_whitespace())
    {
        return false;
    }
    s.split('/')
        .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// `git check-ref-format` (documented rules), plus this system's namespace
/// and leading-dash rules, on a full name.
///
/// Globs (`allow_star`) do not apply the leading-dash rule: it only guards a
/// ref argument that could be read as an option, and a glob that admits a
/// dash-leading name can only expand over refs the principal already sees.
fn oracle_full_ref(name: &str, allow_star: bool) -> bool {
    if name.len() > 1024 {
        return false;
    }
    let ns = if name.starts_with("refs/heads/") {
        "refs/heads/"
    } else if name.starts_with("refs/tags/") {
        "refs/tags/"
    } else {
        return false;
    };
    let short = &name[ns.len()..];
    if short.is_empty() || (!allow_star && short.starts_with('-')) {
        return false;
    }
    if name.ends_with('/') || name.ends_with('.') || name.contains("..") || name.contains("@{") {
        return false;
    }
    for c in name.chars() {
        let bad = (c as u32) < 0x20
            || c == '\u{7f}'
            || matches!(c, ' ' | '~' | '^' | ':' | '?' | '[' | '\\')
            || (c == '*' && !allow_star);
        if bad {
            return false;
        }
    }
    name.split('/')
        .all(|c| !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock"))
}

/// The full name a ref argument denotes, per §4.2 (None = rejected before
/// the format check).
fn oracle_ref_full(s: &str) -> Option<String> {
    if s.is_empty() || s == "HEAD" || s == "@" || s.starts_with('-') {
        return None;
    }
    Some(if s.starts_with("refs/") {
        s.to_string()
    } else if let Some(r) = s.strip_prefix("heads/") {
        format!("refs/heads/{r}")
    } else if let Some(r) = s.strip_prefix("tags/") {
        format!("refs/tags/{r}")
    } else {
        format!("refs/heads/{s}")
    })
}

fn expected_code(e: &CanonError, want: ErrorCode, ctx: &str) {
    assert_eq!(e.code, want, "{ctx}");
    assert!(
        !e.rule.is_empty() && e.rule.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
        "unstable rule name {:?} for {ctx}",
        e.rule
    );
}

// ------------------------------------------------------------- tests

/// Properties 1, 2, 3, 5, 6 for the path-shaped canonicalizers: never
/// panics, answer is a pure function of the input, accepted iff the
/// independent oracle accepts, output is the input verbatim (no decoding,
/// no normalisation), and no accepted path escapes the root.
#[test]
fn paths_and_repos_match_the_oracle() {
    run("paths", |rng, i| {
        let s = input(rng);
        let ctx = format!("case {i}: {s:?}");
        let p = canon::path(&s);
        assert_eq!(p, canon::path(&s), "deterministic {ctx}");
        match &p {
            Ok(c) => {
                assert!(oracle_path(&s), "accepted but oracle rejects {ctx}");
                assert_eq!(*c, s, "output must be the input verbatim {ctx}");
                assert_eq!(canon::path(c), Ok(*c), "idempotent {ctx}");
                assert_eq!(canon::dir_path(c), Ok(*c), "dir_path agrees {ctx}");
                // Containment: normalising (resolving `.`/`..` against a
                // stack) is the identity, and never pops below the root.
                let mut stack: Vec<&str> = Vec::new();
                for seg in c.split('/') {
                    match seg {
                        "." => {}
                        ".." => assert!(stack.pop().is_some(), "escapes root {ctx}"),
                        x => stack.push(x),
                    }
                }
                assert_eq!(stack.join("/"), *c, "not normal {ctx}");
            }
            Err(e) => {
                assert!(
                    !oracle_path(&s),
                    "rejected but oracle accepts {ctx} ({e:?})"
                );
                expected_code(e, ErrorCode::InvalidPath, &ctx);
            }
        }
        let d = canon::dir_path(&s);
        assert_eq!(d.is_ok(), s.is_empty() || oracle_path(&s), "dir_path {ctx}");
        let r = canon::repo_id(&s);
        assert_eq!(r.is_ok(), oracle_repo(&s), "repo_id {ctx}");
        match r {
            Ok(c) => assert_eq!(c, s, "{ctx}"),
            Err(e) => expected_code(&e, ErrorCode::InvalidRepo, &ctx),
        }
        // Rejected raw stays rejected when the caller percent-encodes the
        // bad part: there is no second-chance decoding either way.
        if !s.is_empty() && !oracle_path(&s) && !s.contains('%') {
            let enc = s.replace('/', "%2f");
            assert_eq!(
                canon::path(&enc).is_ok(),
                oracle_path(&enc),
                "encoded variant {ctx}"
            );
        }
    });
}

#[test]
fn dot_dot_never_accepted_in_any_spelling() {
    run("dotdot", |rng, i| {
        let mut segs: Vec<String> = (0..rng.random_range(1..5))
            .map(|_| valid_path(rng))
            .collect();
        let at = rng.random_range(0..segs.len());
        segs.insert(at, "..".to_string());
        let s = segs.join("/");
        let e = canon::path(&s).expect_err(&format!("case {i}: {s:?}"));
        expected_code(&e, ErrorCode::InvalidPath, &s);
        assert!(canon::dir_path(&s).is_err(), "{s:?}");
        assert!(canon::path_glob(&s).is_err() || s.contains('['), "{s:?}");
    });
}

#[test]
fn refs_match_the_oracle() {
    run("refs", |rng, i| {
        let base = match rng.random_range(0..4) {
            0 => adversarial(rng),
            1 => format!("refs/heads/{}", input(rng)),
            2 => format!(
                "{}{}",
                ["heads/", "tags/", "refs/tags/", ""][rng.random_range(0..4)],
                input(rng)
            ),
            _ => {
                let v = format!("refs/heads/{}", valid_path(rng));
                mutate(rng, &v)
            }
        };
        let ctx = format!("case {i}: {base:?}");
        let got = canon::ref_arg(&base);
        assert_eq!(got, canon::ref_arg(&base), "deterministic {ctx}");
        let want = if base == "HEAD" {
            Some(RefArg::Head)
        } else {
            oracle_ref_full(&base)
                .filter(|full| oracle_full_ref(full, false))
                .map(|full| {
                    let bare = !(base.starts_with("refs/")
                        || base.starts_with("heads/")
                        || base.starts_with("tags/"));
                    if bare {
                        RefArg::Bare(base.clone())
                    } else {
                        RefArg::Full(full)
                    }
                })
        };
        match (&got, &want) {
            (Ok(g), Some(w)) => assert_eq!(g, w, "{ctx}"),
            (Err(e), None) => expected_code(e, ErrorCode::InvalidRef, &ctx),
            _ => panic!("ref_arg and oracle disagree: {got:?} vs {want:?} {ctx}"),
        }
        // Idempotence: the canonical spelling is a fixed point.
        if let Ok(RefArg::Full(f)) = &got {
            assert_eq!(canon::ref_arg(f), got, "idempotent {ctx}");
            for c in got.as_ref().unwrap().candidates() {
                assert!(oracle_full_ref(&c, false), "candidate {c:?} {ctx}");
            }
        }
        if let Ok(RefArg::Bare(b)) = &got {
            assert_eq!(canon::ref_arg(b), got, "idempotent {ctx}");
            for c in got.as_ref().unwrap().candidates() {
                assert!(oracle_full_ref(&c, false), "candidate {c:?} {ctx}");
            }
        }
    });
}

#[test]
fn commit_ids_match_the_oracle() {
    run("commits", |rng, i| {
        let s: String = match rng.random_range(0..3) {
            0 => adversarial(rng),
            _ => {
                let n = [0usize, 1, 7, 39, 40, 41, 63, 64, 65][rng.random_range(0..9)];
                let mut h: String = (0..n)
                    .map(|_| b"0123456789abcdefABCDEF"[rng.random_range(0..22)] as char)
                    .collect();
                if rng.random_range(0..6) == 0 && !h.is_empty() {
                    h = mutate(rng, &h);
                }
                h
            }
        };
        let ok = matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit());
        let got = canon::commit_id(&s);
        assert_eq!(got.is_ok(), ok, "case {i}: {s:?}");
        match got {
            Ok(c) => {
                assert_eq!(c, s.to_ascii_lowercase());
                assert_eq!(canon::commit_id(&c), Ok(c.clone()), "idempotent");
            }
            Err(e) => expected_code(&e, ErrorCode::InvalidCommit, &s),
        }
    });
}

// ------------------------------------------------------------- path globs

enum Part {
    Lit(String),
    Alt(Vec<String>),
}

fn glob_atom(rng: &mut Rand) -> &'static str {
    const A: &[&str] = &[
        "a", "b", "x", "ab", "*", "?", "[ab]", "[!a]", "[^b]", "[a-b]", "[]a]", ".", "\u{e9}",
        "a*", "*b",
    ];
    A[rng.random_range(0..A.len())]
}

fn glob_seg(rng: &mut Rand) -> String {
    if rng.random_range(0..6) == 0 {
        return "**".into();
    }
    (0..rng.random_range(1..4))
        .map(|_| glob_atom(rng))
        .collect()
}

fn glob_text(rng: &mut Rand) -> String {
    (0..rng.random_range(1..4))
        .map(|_| glob_seg(rng))
        .collect::<Vec<_>>()
        .join("/")
}

/// A brace-free glob fragment, rarely with a stray `/` or empty text.
fn alt_text(rng: &mut Rand) -> String {
    match rng.random_range(0..12) {
        0 => String::new(),
        1 => "/".into(),
        _ => glob_text(rng),
    }
}

fn gen_glob(rng: &mut Rand) -> (String, Vec<String>) {
    let mut parts = vec![Part::Lit(glob_text(rng))];
    for _ in 0..rng.random_range(0..3) {
        parts.push(Part::Alt(
            (0..rng.random_range(1..4)).map(|_| alt_text(rng)).collect(),
        ));
        if rng.random_range(0..2) == 0 {
            parts.push(Part::Lit(glob_text(rng)));
        }
    }
    let mut pat = String::new();
    let mut exp = vec![String::new()];
    for p in &parts {
        match p {
            Part::Lit(l) => {
                pat.push_str(l);
                exp.iter_mut().for_each(|e| e.push_str(l));
            }
            Part::Alt(a) => {
                pat.push('{');
                pat.push_str(&a.join(","));
                pat.push('}');
                exp = exp
                    .iter()
                    .flat_map(|e| a.iter().map(move |x| format!("{e}{x}")))
                    .collect();
            }
        }
    }
    (pat, exp)
}

/// Reference matcher for one brace-free glob against a path of non-empty
/// segments. `*` `?` and classes stay inside a segment; a whole-segment
/// `**` crosses zero or more segments (at least one when trailing after a
/// prefix); consecutive `**` collapse.
fn ref_match(glob: &str, path: &str) -> bool {
    let mut gs: Vec<&str> = Vec::new();
    for s in glob.split('/') {
        if s == "**" && gs.last() == Some(&"**") {
            continue;
        }
        gs.push(s);
    }
    let ps: Vec<&str> = path.split('/').collect();
    fn go(gs: &[&str], ps: &[&str]) -> bool {
        match gs.split_first() {
            None => ps.is_empty(),
            Some((&"**", rest)) => {
                if rest.is_empty() {
                    return true_if_trailing(ps);
                }
                (0..=ps.len()).any(|k| go(rest, &ps[k..]))
            }
            Some((g, rest)) => match ps.split_first() {
                Some((p, prest)) => seg_match(g, p) && go(rest, prest),
                None => false,
            },
        }
    }
    // A trailing `**` after a prefix needs at least one more segment; a
    // lone `**` matches everything.
    fn true_if_trailing(ps: &[&str]) -> bool {
        !ps.is_empty()
    }
    if gs == ["**"] {
        return true;
    }
    go(&gs, &ps)
}

fn seg_match(g: &str, t: &str) -> bool {
    #[derive(Debug)]
    enum It {
        Star,
        Any,
        Lit(char),
        Class(bool, Vec<(char, char)>),
    }
    let gc: Vec<char> = g.chars().collect();
    let mut items = Vec::new();
    let mut i = 0;
    while i < gc.len() {
        match gc[i] {
            '*' => {
                items.push(It::Star);
                i += 1;
            }
            '?' => {
                items.push(It::Any);
                i += 1;
            }
            '[' => {
                let mut j = i + 1;
                let neg = matches!(gc.get(j), Some('!' | '^'));
                if neg {
                    j += 1;
                }
                let start = j;
                if gc.get(j) == Some(&']') {
                    j += 1;
                }
                while gc[j] != ']' {
                    j += 1;
                }
                let body = &gc[start..j];
                let mut rs = Vec::new();
                let mut k = 0;
                while k < body.len() {
                    if k + 2 < body.len() && body[k + 1] == '-' {
                        rs.push((body[k], body[k + 2]));
                        k += 3;
                    } else {
                        rs.push((body[k], body[k]));
                        k += 1;
                    }
                }
                items.push(It::Class(neg, rs));
                i = j + 1;
            }
            c => {
                items.push(It::Lit(c));
                i += 1;
            }
        }
    }
    let tc: Vec<char> = t.chars().collect();
    fn go(items: &[It], t: &[char]) -> bool {
        match items.split_first() {
            None => t.is_empty(),
            Some((It::Star, rest)) => (0..=t.len()).any(|k| go(rest, &t[k..])),
            Some((it, rest)) => match t.split_first() {
                None => false,
                Some((c, trest)) => {
                    let ok = match it {
                        It::Any => *c != '/',
                        It::Lit(l) => l == c,
                        It::Class(neg, rs) => {
                            let inn = rs.iter().any(|(a, b)| a <= c && c <= b);
                            if *neg { !inn && *c != '/' } else { inn }
                        }
                        It::Star => unreachable!(),
                    };
                    ok && go(rest, trest)
                }
            },
        }
    }
    go(&items, &tc)
}

fn tree_path(rng: &mut Rand) -> String {
    const S: &[&str] = &[
        "a", "b", "x", "ab", "ba", ".", "\u{e9}", "a\nb", "\n", "aa", "bb",
    ];
    (0..rng.random_range(1..5))
        .map(|_| S[rng.random_range(0..S.len())])
        .collect::<Vec<_>>()
        .join("/")
}

/// Property 4 (differential): `path_glob` agrees with the naive reference
/// matcher on the documented grammar, over paths that include newline and
/// non-ASCII names (git allows both), and is accepted exactly when every
/// brace expansion is a well-formed path.
#[test]
fn path_glob_agrees_with_reference_matcher() {
    let mut matched = 0usize;
    let mut total = 0usize;
    run("glob", |rng, i| {
        let (pat, exp) = gen_glob(rng);
        let ctx = format!("case {i}: {pat:?}");
        let want_ok = exp.iter().all(|e| oracle_path(e));
        let got = canon::path_glob(&pat);
        assert_eq!(got.is_ok(), want_ok, "accept/reject {ctx} exp={exp:?}");
        let g = match got {
            Ok(g) => g,
            Err(e) => {
                expected_code(&e, ErrorCode::InvalidGlob, &ctx);
                return;
            }
        };
        assert_eq!(g.matches("a"), g.matches("a"));
        for _ in 0..6 {
            let p = tree_path(rng);
            let want = exp.iter().any(|e| ref_match(e, &p));
            assert_eq!(g.matches(&p), want, "{ctx} path={p:?} regex={}", g.regex());
            total += 1;
            matched += usize::from(want);
        }
    });
    assert!(
        matched * 100 > total,
        "generator never matches: {matched}/{total}"
    );
}

/// Zero false negatives: a pattern built from a visible path matches that
/// path, with `*`, `?` and classes substituted for its characters and `**`
/// for whole directory runs, including paths with newlines and non-ASCII.
#[test]
fn a_glob_derived_from_a_path_matches_it() {
    run("glob_derived", |rng, i| {
        let segs: Vec<String> = (0..rng.random_range(1..5))
            .map(|_| {
                const S: &[&str] = &["a", "b", "ab", "\u{e9}", "a\nb", "x.y", ".h", "q r"];
                S[rng.random_range(0..S.len())].to_string()
            })
            .collect();
        let path = segs.join("/");
        let mut pat: Vec<String> = Vec::new();
        for s in &segs {
            pat.push(match rng.random_range(0..6) {
                0 => "*".into(),
                1 => format!("*{}", s.chars().last().unwrap()),
                2 => s.chars().map(|_| '?').collect(),
                3 => "**".into(),
                // A pattern cannot hold a control char; `?` reaches it.
                _ => s
                    .chars()
                    .map(|c| if c.is_control() { '?' } else { c })
                    .collect(),
            });
        }
        let glob = pat.join("/");
        // Skip patterns the grammar rejects (an `[`-less `]` etc. cannot
        // arise here, so a rejection is itself a failure).
        let g = canon::path_glob(&glob).unwrap_or_else(|e| panic!("case {i}: {glob:?}: {e:?}"));
        assert!(g.matches(&path), "case {i}: glob {glob:?} misses {path:?}");
    });
}

/// Containment: without `**`, `*` `?` and classes never cross a `/`.
#[test]
fn single_star_globs_never_cross_a_separator() {
    run("glob_sep", |rng, i| {
        let mut pat = glob_text(rng);
        while pat.contains("**") {
            pat = pat.replace("**", "*");
        }
        let Ok(g) = canon::path_glob(&pat) else {
            return;
        };
        for _ in 0..8 {
            let p = tree_path(rng);
            if g.matches(&p) {
                assert_eq!(
                    p.split('/').count(),
                    pat.split('/').count(),
                    "case {i}: {pat:?} matched {p:?}"
                );
            }
        }
    });
}

/// Property 1 for globs: arbitrary input never panics and never takes
/// long (brace expansion is capped, regexes are size-limited).
#[test]
fn path_glob_is_total_and_fast() {
    let mut worst = std::time::Duration::ZERO;
    run("glob_total", |rng, i| {
        let s = input(rng);
        let t = std::time::Instant::now();
        let r = canon::path_glob(&s);
        let dt = t.elapsed();
        worst = worst.max(dt);
        assert!(dt.as_millis() < 2000, "case {i}: {dt:?} on {s:?}");
        assert_eq!(r.as_ref().err(), canon::path_glob(&s).as_ref().err());
        if let Err(e) = r {
            expected_code(&e, ErrorCode::InvalidGlob, &s);
        }
    });
    eprintln!("worst path_glob compile: {worst:?}");
}

// ------------------------------------------------------------- ref globs

fn ref_glob_match(glob: &str, name: &str) -> bool {
    // `*` within one component, `**` (any run of stars of length >= 2)
    // across components.
    let g: Vec<char> = glob.chars().collect();
    let n: Vec<char> = name.chars().collect();
    fn go(g: &[char], n: &[char]) -> bool {
        match g.split_first() {
            None => n.is_empty(),
            Some(('*', _)) => {
                let run = g.iter().take_while(|c| **c == '*').count();
                let rest = &g[run..];
                let deep = run >= 2;
                for k in 0..=n.len() {
                    if go(rest, &n[k..]) {
                        return true;
                    }
                    if k < n.len() && !deep && n[k] == '/' {
                        break;
                    }
                }
                false
            }
            Some((c, rest)) => n.first() == Some(c) && go(rest, &n[1..]),
        }
    }
    go(&g, &n)
}

#[test]
fn ref_globs_match_the_oracle() {
    run("ref_glob", |rng, i| {
        const C: &[&str] = &[
            "a", "b", "*", "**", "a*", "*b", "rel-*", "x", "***", "*.lock",
        ];
        let (neg, ns) = (
            rng.random_range(0..4) == 0,
            [
                "refs/heads/",
                "refs/tags/",
                "heads/",
                "tags/",
                "refs/**",
                "",
            ][rng.random_range(0..6)],
        );
        let body = if ns == "refs/**" {
            "refs/**".to_string()
        } else {
            let comps: Vec<&str> = (0..rng.random_range(1..4))
                .map(|_| C[rng.random_range(0..C.len())])
                .collect();
            format!("{ns}{}", comps.join("/"))
        };
        let pat = if rng.random_range(0..5) == 0 {
            mutate(rng, &format!("{}{body}", if neg { "!" } else { "" }))
        } else {
            format!("{}{body}", if neg { "!" } else { "" })
        };
        let ctx = format!("case {i}: {pat:?}");
        let got = canon::ref_glob(&pat);
        let b = pat.strip_prefix('!').unwrap_or(&pat);
        let full = if b.starts_with("refs/") {
            Some(b.to_string())
        } else if let Some(r) = b.strip_prefix("heads/") {
            Some(format!("refs/heads/{r}"))
        } else {
            b.strip_prefix("tags/").map(|r| format!("refs/tags/{r}"))
        };
        let want_ok = !b.is_empty()
            && full
                .as_ref()
                .is_some_and(|f| f == "refs/**" || oracle_full_ref(f, true));
        assert_eq!(got.is_ok(), want_ok, "{ctx}");
        let g = match got {
            Ok(g) => g,
            Err(e) => return expected_code(&e, ErrorCode::InvalidRef, &ctx),
        };
        assert_eq!(g.negated, pat.starts_with('!'));
        assert_eq!(g.pattern, pat);
        let full = full.unwrap();
        for _ in 0..6 {
            let name = format!(
                "{}{}",
                ["refs/heads/", "refs/tags/"][rng.random_range(0..2)],
                (0..rng.random_range(1..4))
                    .map(|_| ["a", "b", "ab", "rel-1", "x", "bb", "a.lock"][rng.random_range(0..7)])
                    .collect::<Vec<_>>()
                    .join("/")
            );
            assert_eq!(
                g.matches(&name),
                ref_glob_match(&full, &name),
                "{ctx} name={name:?}"
            );
        }
        // A star-free glob matches exactly its own full name.
        if !full.contains('*') {
            assert!(g.matches(&full), "{ctx}");
        }
    });
}
