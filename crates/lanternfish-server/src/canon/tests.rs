//! Table-driven canonicalization tests: the strategy P5 cases (`./x`,
//! `a//b`, `..`, trailing slashes, alternative ref spellings) plus encoding,
//! Unicode and case tricks. Each row is `(input, expected)`, where expected
//! is `Ok(canonical)` or `Err(rule)`.

use super::*;

type Row = (&'static str, Result<&'static str, &'static str>);

fn check(
    what: &str,
    rows: &[(String, Result<String, &'static str>)],
    f: impl Fn(&str) -> Result<String, CanonError>,
) {
    let mut failures = Vec::new();
    for (input, want) in rows {
        let got = f(input).map_err(|e| e.rule);
        if &got != want {
            failures.push(format!("{what} {input:?}: want {want:?}, got {got:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn own(rows: &[Row]) -> Vec<(String, Result<String, &'static str>)> {
    rows.iter()
        .map(|(i, w)| (i.to_string(), w.map(str::to_string)))
        .collect()
}

// ------------------------------------------------------------------ paths

const PATH_ROWS: &[Row] = &[
    // Plain.
    ("a", Ok("a")),
    ("a/b/c.go", Ok("a/b/c.go")),
    (".gitignore", Ok(".gitignore")),
    ("a/.hidden/x", Ok("a/.hidden/x")),
    ("...", Ok("...")),
    ("foo.", Ok("foo.")),
    ("a/.../b", Ok("a/.../b")),
    ("..a", Ok("..a")),
    ("a..", Ok("a..")),
    ("a b/c d", Ok("a b/c d")),
    // Strategy P5 cases.
    ("./x", Err("dot_segment")),
    ("a/./b", Err("dot_segment")),
    (".", Err("dot_segment")),
    ("a/.", Err("trailing_slash_or_dot")),
    ("a//b", Err("empty_segment")),
    ("..", Err("dot_dot_segment")),
    ("../x", Err("dot_dot_segment")),
    ("a/../b", Err("dot_dot_segment")),
    ("a/..", Err("dot_dot_segment")),
    ("x/", Err("trailing_slash")),
    ("/x", Err("leading_slash")),
    ("//x", Err("leading_slash")),
    ("/", Err("leading_slash")),
    ("", Err("empty")),
    // No decoding.
    ("%2e%2e/x", Ok("%2e%2e/x")),
    ("a%2Fb", Ok("a%2Fb")),
    ("a%2fb", Ok("a%2fb")),
    ("%00", Ok("%00")),
    ("a%5Cb", Ok("a%5Cb")),
    ("%2E/x", Ok("%2E/x")),
    // Controls and backslash.
    ("a\0b", Err("control_char")),
    ("a\nb", Err("control_char")),
    ("a\rb", Err("control_char")),
    ("a\tb", Err("control_char")),
    ("a\x1bb", Err("control_char")),
    ("a\x7fb", Err("control_char")),
    ("a\\b", Err("backslash")),
    ("..\\x", Err("backslash")),
    // Unicode: bytes, no normalization; lookalikes are distinct names.
    ("caf\u{e9}.txt", Ok("caf\u{e9}.txt")),
    ("cafe\u{301}.txt", Ok("cafe\u{301}.txt")),
    ("a\u{ff0f}b", Ok("a\u{ff0f}b")),
    ("\u{ff0e}\u{ff0e}/x", Ok("\u{ff0e}\u{ff0e}/x")),
    ("a\u{2215}b", Ok("a\u{2215}b")),
    // C1, bidi and zero-width: accepted verbatim (decision in module docs).
    ("a\u{85}b", Ok("a\u{85}b")),
    ("a\u{9b}b", Ok("a\u{9b}b")),
    ("a\u{202e}b", Ok("a\u{202e}b")),
    ("a\u{2066}b", Ok("a\u{2066}b")),
    ("a\u{200b}b", Ok("a\u{200b}b")),
    ("a\u{feff}b", Ok("a\u{feff}b")),
    (".\u{200b}/x", Ok(".\u{200b}/x")),
    // Case is significant (git is bytewise).
    ("README.md", Ok("README.md")),
    ("readme.MD", Ok("readme.MD")),
];

#[test]
fn path_table() {
    // `a/.` hits the dot rule on its last segment.
    let rows: Vec<_> = own(PATH_ROWS)
        .into_iter()
        .map(|(i, w)| {
            let w = if w == Err("trailing_slash_or_dot") {
                Err("dot_segment")
            } else {
                w
            };
            (i, w)
        })
        .collect();
    check("path", &rows, |s| path(s).map(str::to_string));
}

#[test]
fn path_length_limits_are_bytes() {
    let e = "\u{e9}"; // 2 bytes
    let mut rows = vec![
        ("a".repeat(255), Ok("a".repeat(255))),
        ("a".repeat(256), Err("segment_too_long")),
        // 127 x 2 bytes + 1 = 255 bytes: ok. 128 x 2 = 256: too long.
        (
            format!("{}a", e.repeat(127)),
            Ok(format!("{}a", e.repeat(127))),
        ),
        (e.repeat(128), Err("segment_too_long")),
        // A 4-byte char straddling 255: 63 x 4 + 3 = 255 ok; 64 x 4 = 256.
        (
            format!("{}abc", "\u{1f600}".repeat(63)),
            Ok(format!("{}abc", "\u{1f600}".repeat(63))),
        ),
        ("\u{1f600}".repeat(64), Err("segment_too_long")),
    ];
    // Total length: 16 segments of 255 + 15 slashes = 4095; + "/a" = 4097.
    let seg = "a".repeat(255);
    let p4095 = vec![seg.as_str(); 16].join("/");
    assert_eq!(p4095.len(), 4095);
    let p4096 = format!("{p4095}b");
    let mut p4097 = p4095.clone();
    p4097.push_str("/a");
    rows.push((p4095.clone(), Ok(p4095)));
    rows.push((p4096.clone(), Err("segment_too_long")));
    rows.push((p4097, Err("too_long")));
    // Exactly 4096 bytes is accepted: 17 segments of 240 + 16 slashes.
    let s240 = "a".repeat(240);
    let p4096 = vec![s240.as_str(); 17].join("/");
    assert_eq!(p4096.len(), 4096);
    rows.push((p4096.clone(), Ok(p4096.clone())));
    rows.push((format!("{p4096}a"), Err("too_long")));
    check("path", &rows, |s| path(s).map(str::to_string));
}

#[test]
fn path_suggestions() {
    let cases = [
        ("./x", Some("x")),
        ("/x", Some("x")),
        ("//x//y/", Some("x/y")),
        ("x/", Some("x")),
        ("a//b", Some("a/b")),
        ("a/./b", Some("a/b")),
        ("./a/../b", None),
        ("/", None),
        ("..", None),
    ];
    for (input, want) in cases {
        let e = path(input).unwrap_err();
        assert_eq!(e.suggestion.as_deref(), want, "{input:?}");
        let t: ToolError = e.into();
        match want {
            Some(w) => assert_eq!(t.hint.as_deref(), Some(format!("use `{w}`").as_str())),
            None => assert_eq!(t.hint, None),
        }
    }
}

#[test]
fn dir_path_allows_root_only_as_empty() {
    assert_eq!(dir_path(""), Ok(""));
    assert_eq!(dir_path("a/b"), Ok("a/b"));
    for bad in ["/", ".", "./", "a/", "//"] {
        assert!(dir_path(bad).is_err(), "{bad:?}");
    }
}

// ------------------------------------------------------------------ repos

const REPO_ROWS: &[Row] = &[
    ("github.com/spf13/cobra", Ok("github.com/spf13/cobra")),
    ("fixtures/alpha", Ok("fixtures/alpha")),
    ("spf13/cobra", Ok("spf13/cobra")),
    ("cobra", Ok("cobra")),
    // No case folding, no .git stripping (resolution compares bytes).
    ("GitHub.com/spf13/cobra", Ok("GitHub.com/spf13/cobra")),
    (
        "github.com/spf13/cobra.git",
        Ok("github.com/spf13/cobra.git"),
    ),
    ("github.com/spf13/cobra/", Err("trailing_slash")),
    ("/github.com/spf13/cobra", Err("leading_slash")),
    ("github.com//cobra", Err("empty_segment")),
    ("github.com/./cobra", Err("dot_segment")),
    ("github.com/../cobra", Err("dot_segment")),
    ("github.com/spf13/ cobra", Err("whitespace")),
    ("github.com/spf13/cobra\u{a0}", Err("whitespace")),
    ("github.com/spf13/cobra\u{3000}", Err("whitespace")),
    ("github.com/spf13/cobra\0", Err("control_char")),
    ("github.com/spf13/cobra\n", Err("control_char")),
    ("github.com\\spf13", Err("backslash")),
    (
        "github.com%2Fspf13%2Fcobra",
        Ok("github.com%2Fspf13%2Fcobra"),
    ),
    ("", Err("empty")),
];

#[test]
fn repo_table() {
    check("repo", &own(REPO_ROWS), |s| repo_id(s).map(str::to_string));
    assert!(repo_id(&"a".repeat(1025)).is_err());
}

#[test]
fn repo_shorthand() {
    assert_eq!(
        repo_shorthand_suffix("spf13/cobra").as_deref(),
        Some("/spf13/cobra")
    );
    assert_eq!(repo_shorthand_suffix("cobra"), None);
    assert_eq!(repo_shorthand_suffix("github.com/spf13/cobra"), None);
}

// ------------------------------------------------------------------ refs

fn show_ref(r: &RefArg) -> String {
    match r {
        RefArg::Full(f) => format!("full:{f}"),
        RefArg::Bare(b) => format!("bare:{b}"),
        RefArg::Head => "HEAD".into(),
    }
}

const REF_ROWS: &[Row] = &[
    // Accepted spellings.
    ("refs/heads/main", Ok("full:refs/heads/main")),
    ("refs/tags/v1.0", Ok("full:refs/tags/v1.0")),
    ("heads/main", Ok("full:refs/heads/main")),
    ("tags/v1.0", Ok("full:refs/tags/v1.0")),
    ("main", Ok("bare:main")),
    ("feature/x", Ok("bare:feature/x")),
    ("v1.0", Ok("bare:v1.0")),
    ("HEAD", Ok("HEAD")),
    // Case: only exact `HEAD` is HEAD; namespaces are case-sensitive.
    ("head", Ok("bare:head")),
    ("Head", Ok("bare:Head")),
    ("refs/Heads/x", Err("namespace")),
    ("REFS/heads/x", Ok("bare:REFS/heads/x")),
    ("Main", Ok("bare:Main")),
    // Other namespaces.
    ("refs/changes/12/345/6", Err("namespace")),
    ("refs/pull/1/head", Err("namespace")),
    ("refs/remotes/origin/main", Err("namespace")),
    ("refs/notes/commits", Err("namespace")),
    ("refs/stash", Err("namespace")),
    ("refs/heads/", Err("empty_name")),
    ("refs/tags/", Err("empty_name")),
    ("heads/", Err("empty_name")),
    ("refs/", Err("namespace")),
    // check-ref-format.
    ("a..b", Err("dot_dot")),
    ("refs/heads/a..b", Err("dot_dot")),
    ("main@{1}", Err("at_brace")),
    ("@{-1}", Err("at_brace")),
    ("@", Err("at_alone")),
    ("a@b", Ok("bare:a@b")),
    ("main~1", Err("forbidden_char")),
    ("main^", Err("forbidden_char")),
    ("a:b", Err("forbidden_char")),
    ("a?b", Err("forbidden_char")),
    ("a*b", Err("forbidden_char")),
    ("a[b", Err("forbidden_char")),
    ("a\\b", Err("forbidden_char")),
    ("a b", Err("forbidden_char")),
    ("main.lock", Err("lock_suffix")),
    ("a.lock/b", Err("lock_suffix")),
    ("main/", Err("trailing_slash")),
    ("main.", Err("trailing_dot")),
    ("a//b", Err("empty_component")),
    (".hidden", Err("component_leading_dot")),
    ("a/.b", Err("component_leading_dot")),
    ("refs/heads/.x", Err("component_leading_dot")),
    ("-x", Err("leading_dash")),
    ("refs/heads/-x", Err("leading_dash")),
    ("heads/-x", Err("leading_dash")),
    ("a\x7fb", Err("control_char")),
    ("a\x01b", Err("control_char")),
    ("a\nb", Err("control_char")),
    ("", Err("empty")),
    // No decoding; Unicode verbatim.
    ("a%2Fb", Ok("bare:a%2Fb")),
    ("%2e%2e", Ok("bare:%2e%2e")),
    ("ma\u{200b}in", Ok("bare:ma\u{200b}in")),
    ("m\u{e4}in", Ok("bare:m\u{e4}in")),
    ("a\u{ff0f}b", Ok("bare:a\u{ff0f}b")),
];

#[test]
fn ref_table() {
    check("ref", &own(REF_ROWS), |s| ref_arg(s).map(|r| show_ref(&r)));
    let long = format!("refs/heads/{}", "a".repeat(1014));
    assert_eq!(long.len(), 1025);
    assert_eq!(ref_arg(&long).unwrap_err().rule, "too_long");
    let ok = format!("refs/heads/{}", "a".repeat(1013));
    assert!(ref_arg(&ok).is_ok());
}

#[test]
fn ref_candidates() {
    assert_eq!(
        ref_arg("main").unwrap().candidates(),
        vec!["refs/heads/main".to_string(), "refs/tags/main".to_string()]
    );
    assert_eq!(
        ref_arg("tags/v1").unwrap().candidates(),
        vec!["refs/tags/v1".to_string()]
    );
    assert!(ref_arg("HEAD").unwrap().candidates().is_empty());
}

#[test]
fn ref_glob_table() {
    let rows: &[Row] = &[
        ("refs/heads/release/*", Ok("+")),
        ("!refs/tags/*-rc*", Ok("!")),
        ("refs/heads/**", Ok("+")),
        ("refs/**", Ok("+")),
        ("heads/*", Ok("+")),
        ("tags/v1.*", Ok("+")),
        ("release-*", Err("glob_needs_namespace")),
        ("refs/*", Err("namespace")),
        ("refs/pull/*", Err("namespace")),
        ("refs/heads/a..*", Err("dot_dot")),
        ("refs/heads/?", Err("forbidden_char")),
        ("refs/heads/[ab]", Err("forbidden_char")),
        ("refs/heads/*/", Err("trailing_slash")),
        ("refs/heads//*", Err("empty_component")),
        ("refs/heads/*.lock", Err("lock_suffix")),
        ("!", Err("empty")),
        ("", Err("empty")),
    ];
    check("ref_glob", &own(rows), |s| {
        ref_glob(s).map(|g| if g.negated { "!".into() } else { "+".into() })
    });
}

#[test]
fn ref_glob_matching() {
    let g = ref_glob("refs/heads/release/*").unwrap();
    assert!(g.matches("refs/heads/release/1.0"));
    assert!(!g.matches("refs/heads/release/1.0/hotfix"));
    assert!(!g.matches("refs/heads/release"));
    assert!(!g.matches("refs/tags/release/1.0"));
    let g = ref_glob("refs/heads/**").unwrap();
    assert!(g.matches("refs/heads/a/b/c"));
    assert!(!g.matches("refs/tags/a"));
    let g = ref_glob("!refs/tags/*-rc*").unwrap();
    assert!(g.negated);
    assert!(g.matches("refs/tags/v1-rc1"));
    assert!(!g.matches("refs/tags/v1"));
    assert_eq!(g.pattern, "!refs/tags/*-rc*");
    // Literal dots are not regex dots.
    let g = ref_glob("tags/v1.*").unwrap();
    assert!(g.matches("refs/tags/v1.2"));
    assert!(!g.matches("refs/tags/v1x2"));
    let g = ref_glob("refs/**").unwrap();
    assert!(g.matches("refs/heads/x") && g.matches("refs/tags/y"));
}

// ------------------------------------------------------------------ commits

#[test]
fn commit_table() {
    let full1 = "0123456789abcdef0123456789abcdef01234567";
    let full2 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let rows: Vec<(String, Result<String, &'static str>)> = vec![
        (full1.into(), Ok(full1.into())),
        (full1.to_uppercase(), Ok(full1.into())),
        (full2.into(), Ok(full2.into())),
        (full1[..39].into(), Err("abbreviated")),
        (full1[..7].into(), Err("abbreviated")),
        (format!("{full1}0"), Err("bad_length")),
        (full2[..63].into(), Err("bad_length")),
        (format!("{}g", &full1[..39]), Err("not_hex")),
        (format!(" {}", &full1[..39]), Err("not_hex")),
        (format!("{full1}\n"), Err("not_hex")),
        ("HEAD".into(), Err("not_hex")),
        ("main".into(), Err("not_hex")),
        (format!("{full1}^"), Err("not_hex")),
        (format!("{full1}~1"), Err("not_hex")),
        ("".into(), Err("empty")),
        // Fullwidth digits are not hex.
        (format!("{}\u{ff10}", &full1[..39]), Err("not_hex")),
    ];
    check("commit", &rows, commit_id);
}

// ------------------------------------------------------------------ globs

#[test]
fn glob_rejections() {
    let rows: &[Row] = &[
        ("*.go", Ok("ok")),
        ("**/*.go", Ok("ok")),
        ("src/{a,b}/*.rs", Ok("ok")),
        ("", Err("empty")),
        ("/src/*", Err("leading_slash")),
        ("src/", Err("trailing_slash")),
        ("src//x", Err("empty_segment")),
        ("./src/*", Err("dot_segment")),
        ("src/../*", Err("dot_dot_segment")),
        ("{..,a}/x", Err("dot_dot_segment")),
        ("{,a}/x", Err("leading_slash")),
        ("a/{x,}", Err("trailing_slash")),
        ("{}", Err("empty_alternative")),
        ("src\\*", Err("backslash")),
        ("a\0*", Err("control_char")),
        ("src/{a,b", Err("unbalanced_brace")),
        ("src/a,b}", Err("unbalanced_brace")),
        ("src/[ab", Err("unclosed_class")),
        // Segments split on `/` first, so a class never spans one.
        ("src/[a/b]", Err("unclosed_class")),
        ("src/a]", Err("unbalanced_bracket")),
        ("src/[z-a]", Err("bad_range")),
    ];
    check("glob", &own(rows), |s| path_glob(s).map(|_| "ok".into()));
    assert_eq!(path_glob(&"a".repeat(1025)).unwrap_err().rule, "too_long");
}

#[test]
fn glob_alternative_cap_is_the_product() {
    // 8 x 8 = 64: ok. 8 x 9 = 72: refused, though each brace is small.
    let eight = "{a,b,c,d,e,f,g,h}";
    let nine = "{a,b,c,d,e,f,g,h,i}";
    assert!(path_glob(&format!("{eight}/{eight}")).is_ok());
    assert_eq!(
        path_glob(&format!("{eight}/{nine}")).unwrap_err().rule,
        "too_many_alternatives"
    );
    // Nested: {a,{b,c}} is 3 alternatives; 4 x 4 x 4 = 64 ok, x2 refused.
    let four = "{a,{b,{c,d}}}";
    assert!(path_glob(&format!("{four}{four}{four}")).is_ok());
    assert_eq!(
        path_glob(&format!("{four}{four}{four}{{x,y}}"))
            .unwrap_err()
            .rule,
        "too_many_alternatives"
    );
    let wide = format!(
        "{{{}}}",
        (0..65).map(|i| i.to_string()).collect::<Vec<_>>().join(",")
    );
    assert_eq!(path_glob(&wide).unwrap_err().rule, "too_many_alternatives");
}

#[test]
fn glob_matching_table() {
    let cases: &[(&str, &[&str], &[&str])] = &[
        ("*.go", &["a.go", ".go"], &["a/b.go", "a.gox", "a.Go"]),
        (
            "**/*.go",
            &["a.go", "x/a.go", "x/y/a.go"],
            &["a.rs", "x/a.goo"],
        ),
        (
            "a/**/b",
            &["a/b", "a/x/b", "a/x/y/b"],
            &["a/xb", "b", "xa/b"],
        ),
        ("a/**", &["a/x", "a/x/y"], &["a", "ab/x"]),
        ("**", &["a", "a/b/c"], &[]),
        ("**/**/x", &["x", "a/x", "a/b/x"], &["y"]),
        // Fuzz regressions: a trailing run of `**` is one trailing `**`
        // (it used to compile to a regex no valid path matches).
        ("**/**", &["a", "a/b"], &[]),
        ("a/**/**", &["a/b", "a/b/c"], &["a", "b/a"]),
        ("a/**/**/**", &["a/b"], &["a"]),
        // Fuzz regressions: git allows newlines in file names, and `**`
        // (like `*`) has to cross them.
        ("**", &["bb/a\nb"], &[]),
        ("**/x", &["a\nb/x"], &["a\nb/y"]),
        ("a/**", &["a/b\nc/d"], &[]),
        ("a/**/z", &["a/\n/z"], &[]),
        ("a?b", &["a\nb"], &["a/b"]),
        ("src/?.rs", &["src/a.rs"], &["src/ab.rs", "src//.rs"]),
        ("src/[ab].rs", &["src/a.rs", "src/b.rs"], &["src/c.rs"]),
        ("src/[!ab].rs", &["src/c.rs"], &["src/a.rs", "src//.rs"]),
        ("src/[^ab].rs", &["src/c.rs"], &["src/b.rs"]),
        ("src/[]x].rs", &["src/].rs", "src/x.rs"], &["src/y.rs"]),
        ("src/[a-c].rs", &["src/b.rs"], &["src/d.rs", "src/-.rs"]),
        ("[*?].txt", &["*.txt", "?.txt"], &["a.txt"]),
        ("{src,lib}/*.rs", &["src/a.rs", "lib/a.rs"], &["bin/a.rs"]),
        ("a/{b/c,d}", &["a/b/c", "a/d"], &["a/b", "a/c"]),
        // Regex metacharacters are literal.
        ("a.b", &["a.b"], &["axb"]),
        ("a+(b)|c$", &["a+(b)|c$"], &["aab"]),
        ("^x", &["^x"], &["x"]),
        // No decoding, no normalization.
        ("%2e%2e/*", &["%2e%2e/x"], &["../x"]),
        ("caf\u{e9}", &["caf\u{e9}"], &["cafe\u{301}"]),
        ("a\u{ff0f}*", &["a\u{ff0f}b"], &["a/b"]),
        // Case-sensitive.
        ("README*", &["README.md"], &["readme.md"]),
        // `*` matches dotfiles.
        ("*", &[".env", "a"], &["a/b"]),
    ];
    for (pat, yes, no) in cases {
        let g = path_glob(pat).unwrap_or_else(|e| panic!("{pat:?}: {e:?}"));
        for p in *yes {
            assert!(g.matches(p), "{pat:?} should match {p:?} ({})", g.regex());
        }
        for p in *no {
            assert!(
                !g.matches(p),
                "{pat:?} should not match {p:?} ({})",
                g.regex()
            );
        }
    }
}

// ------------------------------------------------------------------ properties

/// Seeded property test: canonical forms round-trip (canonicalizing a
/// canonical path returns it unchanged), and every input built by
/// inserting a rejected construct is rejected.
#[test]
fn seeded_properties() {
    // A tiny xorshift, so this module needs no RNG dependency.
    let mut s: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut next = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let alphabet: &[&str] = &[
        "a", "b", "Z", "0", ".", "-", "_", "%2e", "\u{e9}", "e\u{301}", "\u{200b}", " ", "@",
        "\u{ff0f}",
    ];
    let bad_inserts: &[(&str, &str)] = &[
        ("//", "empty_segment"),
        ("/./", "dot_segment"),
        ("/../", "dot_dot_segment"),
        ("\0", "control_char"),
        ("\n", "control_char"),
        ("\\", "backslash"),
    ];
    for _ in 0..5000 {
        let nseg = 1 + (next() % 5) as usize;
        let mut segs = Vec::new();
        for _ in 0..nseg {
            let len = 1 + (next() % 6) as usize;
            let mut seg = String::new();
            for _ in 0..len {
                seg.push_str(alphabet[(next() % alphabet.len() as u64) as usize]);
            }
            if seg == "." || seg == ".." {
                seg.push('x');
            }
            segs.push(seg);
        }
        let p = segs.join("/");
        assert_eq!(path(&p), Ok(p.as_str()), "{p:?}");
        assert_eq!(path(path(&p).unwrap()), Ok(p.as_str()));
        // Insert a rejected construct between two segments.
        if segs.len() >= 2 {
            let (ins, rule) = bad_inserts[(next() % bad_inserts.len() as u64) as usize];
            let at = 1 + (next() % (segs.len() as u64 - 1)) as usize;
            let left = segs[..at].join("/");
            let right = segs[at..].join("/");
            let bad = if ins.starts_with('/') {
                format!("{left}{ins}{right}")
            } else {
                format!("{left}/{ins}{right}")
            };
            let e = path(&bad).unwrap_err();
            assert_eq!(e.rule, rule, "{bad:?}");
        }
        assert!(path(&format!("/{p}")).is_err());
        assert!(path(&format!("{p}/")).is_err());
        assert!(path(&format!("./{p}")).is_err());

        // Refs: a bare name built from safe characters round-trips through
        // the full spelling.
        let name: String = p
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '/' || *c == '_')
            .collect();
        if !name.is_empty() && ref_arg(&name).is_ok() {
            let full = format!("refs/heads/{name}");
            assert_eq!(ref_arg(&full), Ok(RefArg::Full(full.clone())));
            assert_eq!(
                ref_arg(&format!("heads/{name}")),
                Ok(RefArg::Full(full.clone()))
            );
        }
    }
}
