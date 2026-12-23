//! Round-3 review of the importer (design `sb-import.md` §1 "Version 1
//! scope", §5.1.5 "Ref patterns", §3.1, §10.4): regressions for defects
//! 1-3, the BOM, and the proof test of the one remaining "may match less"
//! use (branch and tag patterns).
//!
//! Each test uses only API that also exists at `fef893d` (`plan`,
//! `answers::parse`, `Plan::exit_code`, `Plan::host`, the policy strings),
//! so the same file shows the defects there.

#[path = "../../lanternfish-server/tests/support/ticks.rs"]
mod ticks;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use lanternfish_daemon::sbimport::glob::Pat;
use lanternfish_daemon::sbimport::{self, Answers, Class, ErrorKind, Opts, Plan, answers};
use lanternfish_scm::policy::Glob;

const SECRETS: &str = "/etc/lanternfish/secrets";

/// The system allocator, counting the allocations of each thread: the
/// patterns a `plan()` builds are strings, so a refusal "before the work"
/// is one with few of them, however fast the machine is.
struct Counting;

thread_local! {
    static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
}

fn count_allocation() {
    // Not there any more while the thread ends.
    let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
}

// SAFETY: every call goes to `System` as it came; the count touches no
// memory of the allocator's (a `const` thread-local without a destructor).
#[allow(unsafe_code)]
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        count_allocation();
        // SAFETY: the caller's contract, passed on.
        unsafe { System.alloc(l) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        // SAFETY: `p` came from `System` with `l`.
        unsafe { System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        count_allocation();
        // SAFETY: `p` came from `System` with `l`; `new` as the caller's.
        unsafe { System.realloc(p, l, new) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

fn run(input: &str, a: &Answers) -> Plan {
    sbimport::plan(input.as_bytes(), a, &Opts::new(SECRETS)).unwrap()
}

fn gh_answers() -> Answers {
    let mut a = Answers::default();
    let c = a.conn("github", "gh");
    c.orgs = [("acme".to_string(), 1)].into_iter().collect();
    c.accept_wider_listing = true;
    a
}

fn refused_at(p: &Plan, ptr: &str) -> bool {
    p.items.iter().any(|i| {
        i.pointer == ptr
            && i.class == Class::Refused
            && i.text.contains("not supported by this importer version")
            && i.text.contains("write this rule by hand")
    })
}

fn all_policy_strings(p: &Plan) -> Vec<String> {
    let mut v = Vec::new();
    for h in &p.hosts {
        for s in &h.policy.policy {
            v.push(s.name.clone());
            v.extend(s.matcher.repos.iter().cloned());
            v.extend(s.matcher.exclude_repos.iter().cloned());
            v.extend(s.refs.include.iter().cloned());
        }
    }
    v
}

// ---- defect 1 (HIGH, widening): overrides and Gerrit patterns ----------------

/// The reviewer's input: an `append` override `acme/*` with `release/*`
/// gave `acme/.github` refs the source never gave it (exit 0,
/// `sb-override-1`). Now the connection is refused, nothing is written for
/// it, and the override is named at its position.
#[test]
fn defect_1_override_append_refuses_the_connection() {
    let p = run(
        r#"{"connections": {"gh": {"type": "github", "orgs": ["acme"],
          "revisions": {"branches": ["main"],
            "overrides": [{"repos": ["acme/*"], "branches": ["release/*"], "mode": "append"}]}}}}"#,
        &gh_answers(),
    );
    assert_eq!(refusal_code(&p), 2, "{:#?}", p.items);
    assert!(p.host("gh").is_none());
    assert!(
        !all_policy_strings(&p)
            .iter()
            .any(|s| s.starts_with("sb-override") || s.contains("release")),
        "{:?}",
        all_policy_strings(&p)
    );
    assert!(refused_at(&p, "/connections/gh/revisions/overrides/0"));
}

/// The narrowing `replace` form, and every other override shape.
#[test]
fn defect_1_override_replace_refuses_the_connection() {
    for (b, ov) in [
        (
            r#"["main", "dev"]"#,
            r#"{"repos": ["acme/*"], "branches": ["main"], "mode": "replace"}"#,
        ),
        (
            r#"["main"]"#,
            r#"{"repos": ["acme/web"], "tags": ["v*"], "mode": "replace"}"#,
        ),
        (r#"["main"]"#, r#"{"repos": ["**"], "branches": ["x"]}"#),
    ] {
        let p = run(
            &format!(
                r#"{{"connections": {{"gh": {{"type": "github", "orgs": ["acme"],
                  "revisions": {{"branches": {b}, "overrides": [{ov}]}}}}}}}}"#
            ),
            &gh_answers(),
        );
        assert_eq!(refusal_code(&p), 2, "{ov}");
        assert!(p.hosts.is_empty(), "{ov}");
        assert!(
            refused_at(&p, "/connections/gh/revisions/overrides/0"),
            "{ov}"
        );
    }
}

/// The reviewer's Gerrit input: `projects ["tools/*", "platform/**"]` gave
/// `sb-not-selected` exclude_repos that kept `tools/.x` and `platform/.y/z`
/// selected. Now each pattern refuses the connection at its position.
#[test]
fn defect_1_gerrit_project_patterns_refuse_the_connection() {
    let mut a = Answers::default();
    let c = a.conn("gerrit", "review");
    c.username = Some("lf".into());
    c.accept_wider_listing = true;
    let p = run(
        r#"{"connections": {"review": {"type": "gerrit", "url": "https://review.corp.test",
          "projects": ["tools/*", "platform/**", "literal"]}}}"#,
        &a,
    );
    assert_eq!(refusal_code(&p), 2, "{:#?}", p.items);
    assert!(p.host("review").is_none());
    assert!(refused_at(&p, "/connections/review/projects/0"));
    assert!(refused_at(&p, "/connections/review/projects/1"));
    // Every glob and extglob character, alone, refuses.
    for pat in ["a?", "a[b]", "{a,b}", "!(a)", "a|b", "+(a)", "@(a)"] {
        let p = run(
            &format!(
                r#"{{"connections": {{"review": {{"type": "gerrit", "url": "https://review.corp.test",
                  "projects": ["{pat}", "tools"]}}}}}}"#
            ),
            &a,
        );
        assert!(p.host("review").is_none(), "{pat}");
        assert!(refused_at(&p, "/connections/review/projects/0"), "{pat}");
    }
    // Literal names stay supported, case-sensitively: `Tools` is not
    // selected by `tools`.
    let p = run(
        r#"{"connections": {"review": {"type": "gerrit", "url": "https://review.corp.test",
          "projects": ["tools", "platform/web"]}}}"#,
        &a,
    );
    assert_eq!(refusal_code(&p), 0, "{:#?}", p.items);
    let h = p.host("review").unwrap();
    let ns = h
        .policy
        .policy
        .iter()
        .find(|s| s.name == "sb-not-selected")
        .unwrap();
    assert!(!ns.matcher.ignore_case);
    assert_eq!(
        ns.matcher.exclude_repos,
        vec![
            "review:platform/web".to_string(),
            "review:tools".to_string()
        ]
    );
}

// ---- the one remaining "less" use: ref patterns ------------------------------

/// The source's reading of a ref pattern (measured, v5.1.16): braces
/// expanded, `*` within one segment only, `**` a whole segment for zero or
/// more segments none starting with `.`, letter case kept, and a `*` at the
/// start of a segment does not match a leading `.` (micromatch
/// `dot: false`). `?` and `[ ]` are not modelled: the importer drops
/// patterns with them. Checked against the measured `ref` rows below.
fn strict_ref(pat: &str, name: &str) -> bool {
    fn expand(p: &str) -> Vec<String> {
        let Some(i) = p.find('{') else {
            return vec![p.to_string()];
        };
        let j = i + p[i..].find('}').unwrap();
        p[i + 1..j]
            .split(',')
            .flat_map(|alt| expand(&format!("{}{alt}{}", &p[..i], &p[j + 1..])))
            .collect()
    }
    fn seg(p: &[u8], s: &[u8], start: bool) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some(b'*') => {
                if start && s.first() == Some(&b'.') {
                    return false;
                }
                (0..=s.len()).any(|k| seg(&p[1..], &s[k..], false))
            }
            Some(c) => s.first() == Some(c) && seg(&p[1..], &s[1..], false),
        }
    }
    fn segs(p: &[&str], n: &[&str]) -> bool {
        match p.split_first() {
            None => n.is_empty(),
            Some((&"**", rest)) => (0..=n.len())
                .any(|k| n[..k].iter().all(|s| !s.starts_with('.')) && segs(rest, &n[k..])),
            Some((s, rest)) => {
                !n.is_empty() && seg(s.as_bytes(), n[0].as_bytes(), true) && segs(rest, &n[1..])
            }
        }
    }
    expand(pat).iter().any(|alt| {
        let ps: Vec<&str> = alt.split('/').collect();
        let ns: Vec<&str> = name.split('/').collect();
        segs(&ps, &ns)
    })
}

/// `git check-ref-format` for a branch name (the rules that matter here):
/// no empty component, no component starting with `.` or ending with
/// `.lock`, no `..`, no `@{`, no control, space, `~ ^ : ? * [ \`, not
/// ending with `.` or `/`.
fn valid_ref(name: &str) -> bool {
    !name.is_empty()
        && !name.ends_with('.')
        && !name.ends_with('/')
        && !name.contains("..")
        && !name.contains("@{")
        && !name
            .chars()
            .any(|c| c.is_control() || " ~^:?*[\\".contains(c))
        && name
            .split('/')
            .all(|c| !c.is_empty() && !c.starts_with('.') && !c.ends_with(".lock"))
}

/// The generated `refs.include` globs of one branch pattern (empty when
/// the pattern was dropped and named).
fn ref_globs(pat: &str, tag: bool) -> Vec<Glob> {
    let key = if tag { "tags" } else { "branches" };
    let p = run(
        &format!(
            r#"{{"connections": {{"gh": {{"type": "github", "orgs": ["acme"],
              "revisions": {{"{key}": ["{pat}"]}}}}}}}}"#
        ),
        &gh_answers(),
    );
    let h = p.host("gh").unwrap();
    let sel = h
        .policy
        .policy
        .iter()
        .find(|s| s.name == "sb-selected")
        .unwrap();
    sel.refs
        .include
        .iter()
        .filter(|g| g.starts_with("refs/"))
        .map(|g| Glob::parse(g).unwrap())
        .collect()
}

/// The proof test of `ref_less` (design §5.1.5, "Ref patterns"): over
/// grammar-accepted branch and tag patterns and every valid ref name built
/// from mixed-case, dotted and multi-segment components, a generated glob
/// matches a ref only if the strict reading of the source pattern does.
#[test]
fn ref_globs_match_nothing_the_source_does_not() {
    let pats = [
        "main",
        "release/*",
        "release/*/x",
        "*",
        "*/*",
        "v*",
        "v{1,2}.*",
        "*.lock-free",
        "feat-*",
        "*-rc",
        "a*b",
        "{main,dev}",
        "Release/*",
        "x.y",
        "*.y",
        "re*se/{a,b}*",
        "release/**",
        "**",
        "rel?",
        "rel[ab]",
    ];
    let comps = [
        "a",
        "A",
        "b",
        "ab",
        "aXb",
        "main",
        "dev",
        "Main",
        "release",
        "Release",
        "rele",
        "x.y",
        "v1.0",
        "v2.x",
        "v3.0",
        "feat-1",
        "1-rc",
        "x",
        "y",
        ".y",
        "a.lock-free",
    ];
    let mut names: Vec<String> = Vec::new();
    for a in comps {
        names.push(a.to_string());
        for b in comps {
            names.push(format!("{a}/{b}"));
            for c in ["x", ".x", "A"] {
                names.push(format!("{a}/{b}/{c}"));
            }
        }
    }
    let mut checked = 0;
    let mut bad = Vec::new();
    for pat in pats {
        for tag in [false, true] {
            let prefix = if tag { "refs/tags/" } else { "refs/heads/" };
            let globs = ref_globs(pat, tag);
            for n in names.iter().filter(|n| valid_ref(n)) {
                let full = format!("{prefix}{n}");
                if globs.iter().any(|g| g.matches(&full)) {
                    checked += 1;
                    if !strict_ref(pat, n) {
                        bad.push(format!("{pat} -> {full}"));
                    }
                }
            }
        }
    }
    assert!(checked > 200, "{checked} matches checked");
    assert!(bad.is_empty(), "wider than the source:\n{}", bad.join("\n"));
    // `?` and `[ ]` are dropped (named): no glob. `**` is kept: it matches
    // zero or more segments in both dialects (measured).
    for pat in ["rel?", "rel[ab]"] {
        assert!(ref_globs(pat, false).is_empty(), "{pat}");
    }
    for pat in ["release/**", "**"] {
        assert!(!ref_globs(pat, false).is_empty(), "{pat}");
    }
}

/// The premise of the proof: the generated `*` does match a component that
/// starts with `.`, which a `dot: false` source would not; such a name is
/// never a ref, because git refuses it.
#[test]
fn ref_dot_premise_is_git_ref_format() {
    let g = ref_globs("release/*", false);
    assert!(g.iter().any(|g| g.matches("refs/heads/release/.x")));
    assert!(!strict_ref("release/*", "release/.x"));
    assert!(!valid_ref("release/.x"));
    assert!(!valid_ref(".x"));
    assert!(valid_ref("release/x.y"));
}

// ---- defect 2 (HIGH, unsafe text): invisible characters ----------------------

/// The reviewer's answer: a Gerrit username holding U+200B, U+2060,
/// U+00AD and U+E0041 reached `lanternfish.toml` (exit 0). Now the answers
/// file is refused (exit 1), and the error does not echo the value.
#[test]
fn defect_2_invisible_characters_in_answers_are_refused() {
    let text = "[gerrit.review]\nusername = \"lf\\u200bbo\\u2060t\\u00ad\\U000E0041\"\n";
    let e = answers::parse(text.as_bytes(), std::path::Path::new(SECRETS)).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Answers);
    let msg = e.to_string();
    for c in ['\u{200b}', '\u{2060}', '\u{ad}', '\u{e0041}'] {
        assert!(!msg.contains(c), "{msg}");
    }
    for one in [
        "\\u00ad",
        "\\u200b",
        "\\u2060",
        "\\U000E0041",
        "\\u180e",
        "\\ufeff",
    ] {
        let text = format!("[gerrit.review]\nusername = \"lf{one}bot\"\n");
        assert!(
            answers::parse(text.as_bytes(), std::path::Path::new(SECRETS)).is_err(),
            "{one}"
        );
    }
}

/// The same characters in config strings never reach a generated value:
/// each position is refused or dropped with a named item, and no policy or
/// config string of the plan holds one.
#[test]
fn defect_2_invisible_characters_in_config_never_reach_output() {
    let bad = [
        "\\u200b",
        "\\u2060",
        "\\u00ad",
        "\\udb40\\udc41",
        "\\u3164",
        "\\ufe0f",
        // Round 5: a letter followed by combining marks with the Alphabetic
        // property (U+0345 passes is_alphanumeric).
        "\\u0430\\u0345\\u0345\\u0345",
        "\\u0301",
        // Round 6: every combining mark (general category M), the marks
        // Indic and Thai scripts need included: Mn, Mc, Me.
        "\\u0915\\u094d",
        "\\u0915\\u093f",
        "\\u0e01\\u0e31",
        "\\u20dd",
    ];
    let mut a = gh_answers();
    a.conn("gerrit", "review").username = Some("lf".into());
    a.conn("gerrit", "review").accept_wider_listing = true;
    for c in bad {
        for (ptr, input) in [
            (
                "/connections/g/url",
                format!(
                    r#"{{"connections": {{"g": {{"type": "git", "url": "https://g.test/a{c}b.git"}}}}}}"#
                ),
            ),
            (
                "/connections/gh/repos/0",
                format!(
                    r#"{{"connections": {{"gh": {{"type": "github", "repos": ["acme/x{c}y"]}}}}}}"#
                ),
            ),
            (
                "/connections/gh/exclude/repos/0",
                format!(
                    r#"{{"connections": {{"gh": {{"type": "github", "orgs": ["acme"], "exclude": {{"repos": ["acme/x{c}y"]}}}}}}}}"#
                ),
            ),
            (
                "/connections/gh/revisions/branches/0",
                format!(
                    r#"{{"connections": {{"gh": {{"type": "github", "orgs": ["acme"], "revisions": {{"branches": ["re{c}l"]}}}}}}}}"#
                ),
            ),
            (
                "/connections/review/projects/0",
                format!(
                    r#"{{"connections": {{"review": {{"type": "gerrit", "url": "https://review.corp.test", "projects": ["to{c}ols", "ok"]}}}}}}"#
                ),
            ),
            (
                "/connections/review/url",
                format!(
                    r#"{{"connections": {{"review": {{"type": "gerrit", "url": "https://rev{c}iew.corp.test", "projects": ["ok"]}}}}}}"#
                ),
            ),
        ] {
            // Where the source's schema already rejects the character (a
            // GitHub name follows ^[\w.-]+\/[\w.-]+$, a URL has no space
            // class), the whole file is refused (exit 1) and nothing is
            // written.
            let p = match sbimport::plan(input.as_bytes(), &a, &Opts::new(SECRETS)) {
                Err(e) => {
                    assert_eq!(e.kind(), ErrorKind::Schema, "{input}: {e}");
                    continue;
                }
                Ok(p) => p,
            };
            for h in &p.hosts {
                let cfg = format!("{:?}", h.config);
                for s in all_policy_strings(&p).iter().chain([&cfg]) {
                    assert!(
                        !s.chars().any(|c| matches!(
                            c,
                            '\u{200b}'
                                | '\u{2060}'
                                | '\u{ad}'
                                | '\u{e0041}'
                                | '\u{3164}'
                                | '\u{fe0f}'
                                | '\u{345}'
                                | '\u{301}'
                        )),
                        "{input}: {s:?}"
                    );
                }
            }
            assert!(
                p.items.iter().any(|i| i.pointer == ptr
                    && matches!(i.class, Class::Refused | Class::FalseNegative)),
                "{input}: {ptr} not named: {:#?}",
                p.items
            );
        }
    }
}

// ---- defect 3 (LOW): overall caps ---------------------------------------------

fn plan_within(input: String, limit: Duration) -> Result<Plan, sbimport::ImportError> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut a = Answers::default();
        let c = a.conn("azuredevops", "ado");
        c.accept_wider_listing = true;
        let p = sbimport::plan(input.as_bytes(), &a, &Opts::new(SECRETS));
        let _ = tx.send(p);
    });
    let t = Instant::now();
    rx.recv_timeout(limit)
        .unwrap_or_else(|_| panic!("plan() did not finish within {limit:?} ({:?})", t.elapsed()))
}

/// The refusal of an import of `orgs` × `excl` patterns, and that `plan`
/// built none of them first: it allocates in proportion to the input's
/// `orgs + excl` strings, a small part of the patterns' number. (One that
/// went through them all without building any would show in the time.)
fn refused_unbuilt(input: String, orgs: usize, excl: usize) -> sbimport::ImportError {
    let (tx, rx) = mpsc::channel();
    let t = ticks::Ticks::start();
    std::thread::spawn(move || {
        let mut a = Answers::default();
        let c = a.conn("azuredevops", "ado");
        c.accept_wider_listing = true;
        let opts = Opts::new(SECRETS);
        let before = ALLOCATIONS.get();
        let p = sbimport::plan(input.as_bytes(), &a, &opts);
        let _ = tx.send((p, ALLOCATIONS.get() - before));
    });
    let (p, allocations) = rx.recv_timeout(Duration::from_secs(60)).unwrap();
    let took = t.elapsed();
    eprintln!("plan() made {allocations} allocations in {took:?}");
    let most = 40 * (orgs + excl);
    assert!(most < orgs * excl / 4, "the limit tells nothing");
    assert!(
        allocations < most,
        "{allocations} allocations before the refusal of {} patterns",
        orgs * excl
    );
    // Far above the refusal's cost (some hundredths of a second), and in
    // ticks, which a busy machine does not add to.
    assert!(took < Duration::from_secs(1), "{took:?}");
    p.unwrap_err()
}

fn ado_input(orgs: usize, excl: usize) -> String {
    let abc = "{a,b,c,d,e,f,g,h}";
    let o: Vec<String> = (0..orgs).map(|i| format!("\"o{i}\"")).collect();
    let e: Vec<String> = (0..excl).map(|i| format!("\"P{i}/{abc}{abc}\"")).collect();
    format!(
        r#"{{"connections": {{"ado": {{"type": "azuredevops", "token": {{"env": "ADO"}}, "deploymentType": "cloud",
          "orgs": [{}], "exclude": {{"repos": [{}]}}}}}}}}"#,
        o.join(", "),
        e.join(", ")
    )
}

/// The reviewer's shape (300 exclusions with brace groups; at `fef893d`
/// 300 organizations took 84 s, 1.0 GB and 189 MB of output, there with
/// `{a..h}`, which the grammar now refuses, so comma braces here). On Azure
/// DevOps a brace group is now one `*` (names may hold braces), so 700
/// organizations make the estimate pass the bound: the import is refused
/// with a bound error before any translation. The message tells that
/// refusal ("would generate at least") from one made during or after it.
#[test]
fn defect_3_overall_cap_refuses_before_the_work() {
    let input = ado_input(700, 300);
    let e = refused_unbuilt(input, 700, 300);
    assert_eq!(e.kind(), ErrorKind::Bound);
    assert!(e.to_string().contains("would generate at least"), "{e}");
    assert!(e.to_string().contains("policy patterns"), "{e}");
}

/// Every Azure DevOps exclusion applies to every organisation (`P<i>/x`):
/// the estimate counts it once per organisation, and the work counts it
/// again before each pattern's fan-out. 5,000 organisations × 2,000 such
/// exclusions (10^7 globs) are refused before any is built. Only the
/// estimate says "would generate at least", and with the full product: the
/// refusal after the work ("would generate more than") reads the same
/// whether or not the work was cut short, so it does not count here.
#[test]
fn defect_3_literal_fan_out_is_counted_in_the_work() {
    let o: Vec<String> = (0..5_000).map(|i| format!("\"o{i}\"")).collect();
    let e: Vec<String> = (0..2_000).map(|i| format!("\"P{i}/x\"")).collect();
    let input = format!(
        r#"{{"connections": {{"ado": {{"type": "azuredevops", "token": {{"env": "ADO"}}, "deploymentType": "cloud",
          "orgs": [{}], "exclude": {{"repos": [{}]}}}}}}}}"#,
        o.join(", "),
        e.join(", ")
    );
    let e = refused_unbuilt(input, 5_000, 2_000);
    assert_eq!(e.kind(), ErrorKind::Bound, "{e}");
    assert!(
        e.to_string()
            .contains("would generate at least 10000000 policy patterns"),
        "{e}"
    );
}

/// Wildcard patterns apply to every organisation too (the source's string
/// has no organisation part): counted in the estimate and in the work.
#[test]
fn defect_3_wildcard_fan_out_is_counted_in_the_work() {
    let o: Vec<String> = (0..3_500).map(|i| format!("\"o{i}\"")).collect();
    let e: Vec<String> = (0..60).map(|i| format!("\"*a*b{i}*/x\"")).collect();
    let input = format!(
        r#"{{"connections": {{"ado": {{"type": "azuredevops", "token": {{"env": "ADO"}}, "deploymentType": "cloud",
          "orgs": [{}], "exclude": {{"repos": [{}]}}}}}}}}"#,
        o.join(", "),
        e.join(", ")
    );
    let t = Instant::now();
    let r = plan_within(input, Duration::from_secs(30));
    eprintln!("plan() took {:?}", t.elapsed());
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    assert_eq!(r.unwrap_err().kind(), ErrorKind::Bound);
}

/// Just under the lower-bound check the work is done and still bounded:
/// the import either completes or is refused by the running count, within
/// the time limit.
#[test]
fn defect_3_near_the_cap_is_time_bounded() {
    let t = Instant::now();
    let r = plan_within(ado_input(40, 70), Duration::from_secs(30));
    eprintln!("plan() took {:?}", t.elapsed());
    match r {
        Ok(p) => {
            let n: usize = all_policy_strings(&p).len();
            assert!(n <= 200_100, "{n}");
        }
        Err(e) => assert_eq!(e.kind(), ErrorKind::Bound, "{e}"),
    }
}

// ---- BOM ----------------------------------------------------------------------

/// A leading UTF-8 byte-order mark refuses the file (round 6): Sourcebot
/// reads the file as UTF-8 text that keeps U+FEFF, and neither
/// strip-json-comments (5.0.2 read) nor JSON.parse accepts it, so the
/// source rejects the file. The answers file is lanternfish's own and
/// still accepts one.
#[test]
fn a_leading_bom_refuses_the_file() {
    let body = r#"{"connections": {"gh": {"type": "github", "orgs": ["acme"]}}}"#;
    let with = format!("\u{feff}{body}");
    let a = gh_answers();
    run(body, &a);
    let e = sbimport::plan(with.as_bytes(), &a, &Opts::new(SECRETS)).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Syntax);
    assert!(e.to_string().contains("byte-order mark"), "{e}");
    let ans = "\u{feff}[gerrit.review]\nusername = \"lf\"\n";
    assert!(answers::parse(ans.as_bytes(), std::path::Path::new(SECRETS)).is_ok());
}

/// The measured `ref` rows (`verified-dialect.tsv`, Sourcebot v5.1.16):
/// the strict reading agrees with every row the grammar accepts, and the
/// generated branch and tag globs match the full ref exactly when the
/// source matches the short name, for every row whose pattern is
/// translated. Ambiguous short names (`heads/X`) are rows too: the
/// generated glob is checked against `refs/heads/heads/X`, the ref such a
/// name stands for literally; the ambiguity itself is a named difference.
#[test]
fn measured_ref_rows_hold() {
    let data = include_str!("fixtures/sourcebot/verified-dialect.tsv");
    let mut rows = 0;
    let mut bad = Vec::new();
    for line in data.lines().filter(|l| l.starts_with("ref\t")) {
        let f: Vec<&str> = line.split('\t').collect();
        let (pat, name, result) = (f[1], f[2], f[3]);
        // Texts that are not ref names (`release/`, empty) cannot occur.
        if pat.starts_with("json:") || Pat::check(pat).is_err() || !valid_ref(name) {
            continue;
        }
        let want = result == "match";
        if strict_ref(pat, name) != want && !pat.contains(['?', '[']) {
            bad.push(format!("strict reading disagrees: {line}"));
        }
        for tag in [false, true] {
            let globs = ref_globs(pat, tag);
            if globs.is_empty() {
                continue;
            }
            let prefix = if tag { "refs/tags/" } else { "refs/heads/" };
            let full = format!("{prefix}{name}");
            if globs.iter().any(|g| g.matches(&full)) != want {
                bad.push(format!("generated glob differs ({prefix}): {line}"));
            }
        }
        rows += 1;
    }
    assert!(rows >= 30, "{rows} rows");
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The source's 64-revision cut (v5.1.16: the default branch, then
/// matching branches, then matching tags, cut to 64): `refs.max_refs = 64`
/// with patterns, and the differences named (branch-only, with tags, and
/// the `heads/X` ambiguity).
#[test]
fn revision_cap_and_ambiguity_are_named() {
    for (revs, tags) in [
        (r#"{"branches": ["release/*"]}"#, false),
        (r#"{"branches": ["main"], "tags": ["v*"]}"#, true),
    ] {
        let p = run(
            &format!(
                r#"{{"connections": {{"gh": {{"type": "github", "orgs": ["acme"], "revisions": {revs}}}}}}}"#
            ),
            &gh_answers(),
        );
        let h = p.host("gh").unwrap();
        let sel = h
            .policy
            .policy
            .iter()
            .find(|s| s.name == "sb-selected")
            .unwrap();
        assert_eq!(sel.refs.max_refs, Some(64), "{revs}");
        let texts: Vec<&str> = p
            .items
            .iter()
            .filter(|i| i.pointer == "/connections/gh/revisions")
            .map(|i| i.text.as_str())
            .collect();
        assert!(
            texts
                .iter()
                .any(|t| t.contains("heads/X") && t.contains("heads/tags/X")),
            "{texts:?}"
        );
        assert_eq!(
            texts.iter().any(|t| t.contains("likely widening (OD8") && t.contains("tags are dropped first")),
            tags,
            "{texts:?}"
        );
    }
    // No patterns: the default branch only, no cap.
    let p = run(
        r#"{"connections": {"gh": {"type": "github", "orgs": ["acme"]}}}"#,
        &gh_answers(),
    );
    let h = p.host("gh").unwrap();
    assert!(h.policy.policy.iter().all(|s| s.refs.max_refs.is_none()));
}

/// The exit code before round 6 (review 5 item E): 2 only for a refusal or
/// a held answer. Tests about translation assert this; the round-6 exit
/// code, which also counts every loss and residual, is pinned in
/// `sb_import.rs` `exit_codes` and `sb_import_core.rs`
/// `exit_two_for_every_gap_and_zero_only_when_complete`.
fn refusal_code(p: &Plan) -> i32 {
    use lanternfish_daemon::sbimport::Class as C;
    if p.items
        .iter()
        .any(|i| matches!(i.class, C::Refused | C::Held))
    {
        2
    } else {
        0
    }
}
