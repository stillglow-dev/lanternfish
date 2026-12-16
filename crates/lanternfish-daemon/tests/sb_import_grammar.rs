//! The pattern grammar (design `sb-import.md` §5.1.5, "Grammar"), the case
//! rule, the report's loss sections, the matcher bound and the choke point.
//! Regressions for the round-2 review findings 1-7.
//!
//! Only `plan()`, the policy structs, the binary and class names compared
//! as their `Debug` text are used, so this file also builds against the
//! sources before the change (3c87c76), where each finding test fails.

use std::path::Path;
use std::process::Command;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use lanternfish_daemon::sbimport::{self, Answers, Item, Opts, Plan};

// ---- helpers ----------------------------------------------------------------

fn run(input: &str, a: &Answers) -> Plan {
    sbimport::plan(input.as_bytes(), a, &Opts::new("/etc/lanternfish/secrets"))
        .unwrap_or_else(|e| panic!("{e}"))
}

fn class(i: &Item) -> String {
    format!("{:?}", i.class)
}

/// The last item of connection `label` at `ptr`.
fn at<'p>(p: &'p Plan, label: &str, ptr: &str) -> Option<&'p Item> {
    p.items
        .iter()
        .rfind(|i| i.conn.as_deref() == Some(label) && i.pointer == ptr)
}

/// Every string a generated policy of the plan holds.
fn policy_strings(p: &Plan) -> Vec<String> {
    let mut out = Vec::new();
    for h in &p.hosts {
        for s in &h.policy.policy {
            out.extend(s.matcher.repos.iter().cloned());
            out.extend(s.matcher.exclude_repos.iter().cloned());
            out.extend(s.refs.include.iter().cloned());
        }
    }
    out
}

/// A GitHub connection `gh` on orgs `acme` and `42`, with `extra` JSON
/// members (exclusions, revisions).
fn github(extra: &str) -> Plan {
    let mut a = Answers::default();
    let c = a.conn("github", "gh");
    c.accept_wider_listing = true;
    c.orgs = [("acme".to_string(), 1), ("42".to_string(), 2)]
        .into_iter()
        .collect();
    run(
        &format!(
            r#"{{"connections": {{"gh": {{"type": "github", "orgs": ["acme", "42"]{extra}}}}}}}"#
        ),
        &a,
    )
}

fn github_excl(pat_json: &str) -> Plan {
    github(&format!(r#", "exclude": {{"repos": [{pat_json}]}}"#))
}

/// The exclusion at index 0 is refused, the connection with it: exit 2,
/// no host, and the refusal names no part of the pattern.
fn assert_refused(p: &Plan, label: &str, ptr: &str, host: &str, what: &str) {
    let it = at(p, label, ptr).unwrap_or_else(|| panic!("{what}: no item: {:#?}", p.items));
    assert_eq!(class(it), "Refused", "{what}: {it:#?}");
    assert_eq!(refusal_code(p), 2, "{what}");
    assert!(p.host(host).is_none(), "{what}: host emitted");
}

const GH_EXCL: &str = "/connections/gh/exclude/repos/0";

// ---- finding 1: unknown syntax was passed through as EXACT ------------------

/// `acme/repo-{1..3}`, `acme/x{1..9..2}`, `acme/(web|api)` and
/// `acme/web|api` were literal text labelled EXACT (a widening: the source
/// excludes `acme/repo-1`, lanternfish indexed it). Now refused, exit 2,
/// and the refusal names the construct (since round 5 every brace is
/// refused: write the alternatives as separate patterns).
#[test]
fn r2_finding_1_brace_ranges_and_alternation_are_refused() {
    for (pat, construct) in [
        ("acme/repo-{1..3}", "separate patterns"),
        ("acme/x{1..9..2}", "separate patterns"),
        ("acme/(web|api)", "parentheses"),
        ("acme/web|api", "| alternative"),
    ] {
        let p = github_excl(&format!("\"{pat}\""));
        assert_refused(&p, "gh", GH_EXCL, "gh", pat);
        let it = at(&p, "gh", GH_EXCL).unwrap();
        assert!(it.text.contains(construct), "{pat}: {}", it.text);
        assert!(!it.text.contains(pat), "{pat}: echoed");
    }
}

// ---- finding 2: a leading ./ ------------------------------------------------

#[test]
fn r2_finding_2_leading_dot_slash_is_refused() {
    let p = github_excl(r#""./acme/web""#);
    assert_refused(&p, "gh", GH_EXCL, "gh", "./acme/web");
    assert!(at(&p, "gh", GH_EXCL).unwrap().text.contains("leading ./"));
    for s in policy_strings(&p) {
        assert!(!s.contains("./"), "{s}");
    }
}

// ---- finding 3: single-alternative and empty braces -------------------------

#[test]
fn r2_finding_3_single_and_empty_braces_are_refused() {
    for (pat, construct) in [("acme/{web}", "brace group"), ("acme/web{}", "brace group")] {
        let p = github_excl(&format!("\"{pat}\""));
        assert_refused(&p, "gh", GH_EXCL, "gh", pat);
        assert!(
            at(&p, "gh", GH_EXCL).unwrap().text.contains(construct),
            "{pat}"
        );
    }
}

// ---- finding 4: ranges in revisions and in "less" selections ----------------

/// Branches `release-{1..3}` became `refs/heads/release-1..3`, reported
/// Translated. Now a named false negative (dropping a ref pattern only
/// narrows, rule 2; the item names it, rule 1), exit 0. The same gap in
/// `less()`: a Gerrit selection pattern `platform/x{1..3}`.
#[test]
fn r2_finding_4_ranges_in_revisions_and_selections_are_named() {
    for (key, pat) in [("branches", "release-{1..3}"), ("tags", "v{1..3}")] {
        let p = github(&format!(r#", "revisions": {{"{key}": ["{pat}"]}}"#));
        let ptr = format!("/connections/gh/revisions/{key}/0");
        let it = at(&p, "gh", &ptr).unwrap_or_else(|| panic!("{ptr}: {:#?}", p.items));
        assert_eq!(class(it), "FalseNegative", "{it:#?}");
        assert_eq!(refusal_code(&p), 0);
        for s in policy_strings(&p) {
            assert!(!s.contains(".."), "{key}: {s}");
        }
    }
    let mut a = Answers::default();
    let c = a.conn("gerrit", "review");
    c.accept_wider_listing = true;
    c.username = Some("lf".into());
    let p = run(
        r#"{"connections": {"review": {"type": "gerrit", "url": "https://review.corp.test",
          "projects": ["platform/x{1..3}", "tools"]}}}"#,
        &a,
    );
    let it = at(&p, "review", "/connections/review/projects/0").unwrap();
    assert_eq!(class(it), "FalseNegative", "{it:#?}");
    for s in policy_strings(&p) {
        assert!(!s.contains(".."), "{s}");
    }
}

// ---- finding 5: format characters reached the policy file -------------------

/// U+202E, U+200B and U+2067 in an exclusion were written verbatim into
/// the policy. Now refused (outside ASCII), and the character reaches no
/// item and no policy string. (The source text holds JSON escapes only.)
#[test]
fn r2_finding_5_format_characters_are_refused_and_never_echoed() {
    for (esc, ch) in [
        ("\\u202e", '\u{202e}'),
        ("\\u200b", '\u{200b}'),
        ("\\u2067", '\u{2067}'),
    ] {
        let p = github_excl(&format!("\"acme/a{esc}b\""));
        assert_refused(&p, "gh", GH_EXCL, "gh", esc);
        for it in &p.items {
            assert!(!it.text.contains(ch) && !it.pointer.contains(ch), "{it:#?}");
        }
        for s in policy_strings(&p) {
            assert!(!s.contains(ch), "{esc}: {s:?}");
        }
    }
}

// ---- finding 6: the matcher's bound -----------------------------------------

/// Run `plan` in a thread and fail at `limit` instead of waiting for it.
fn plan_within(input: String, a: Answers, limit: Duration) -> (Plan, Duration) {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let p = sbimport::plan(input.as_bytes(), &a, &Opts::new("/etc/lanternfish/secrets"));
        let _ = tx.send(p.map_err(|e| e.to_string()));
    });
    let t = Instant::now();
    match rx.recv_timeout(limit) {
        Ok(p) => (p.unwrap_or_else(|e| panic!("{e}")), t.elapsed()),
        Err(_) => panic!("plan() did not finish within {limit:?}"),
    }
}

/// The reviewer's input: a Gitea host of three 63-character labels and 20
/// exclusions `a*a*a*a*b/x<k>` (41.6 s before), and the same with a
/// literal prefix in front of each (the brace variants of earlier rounds
/// are refused since round 5). All finish well within the limit in a
/// debug build; none is a grammar refusal.
#[test]
fn r2_finding_6_star_runs_against_long_host_labels_are_time_bounded() {
    let label = "a".repeat(63);
    let host = format!("{label}.{label}.{label}");
    // (name, brace prefix, exit)
    for (name, prefix, exit) in [
        ("plain", "", 0),
        ("prefix", "aa", 0),
        ("prefix8", "aaaabbab", 0),
    ] {
        let pats: Vec<String> = (0..20)
            .map(|k| format!("\"{prefix}a*a*a*a*b/x{k}\""))
            .collect();
        let input = format!(
            r#"{{"connections": {{"tea": {{"type": "gitea", "url": "https://{host}",
              "orgs": ["acme"], "exclude": {{"repos": [{}]}}}}}}}}"#,
            pats.join(", ")
        );
        if prefix.is_empty() {
            assert!(pats.join(", ").len() >= 300, "{}", pats.join(", ").len());
        }
        let mut a = Answers::default();
        a.conn("gitea", "tea").accept_wider_listing = true;
        let (p, took) = plan_within(input, a, Duration::from_secs(5));
        eprintln!(
            "{name}: plan() took {took:?}, exit {}, {} bytes of patterns",
            refusal_code(&p),
            pats.join(", ").len()
        );
        assert_eq!(refusal_code(&p), exit, "{name}");
        for k in 0..20 {
            let ptr = format!("/connections/tea/exclude/repos/{k}");
            let it = at(&p, "tea", &ptr).unwrap_or_else(|| panic!("{ptr}: {:#?}", p.items));
            assert!(
                !it.text.contains("does not translate"),
                "{name}: a grammar refusal never reaches the matcher: {}",
                it.text
            );
        }
    }
}

// ---- finding 7: definite and possible losses in separate sections -----------

/// The report lists definite and possible losses under separate headings,
/// each saying how the exit code treats it.
#[test]
fn r2_finding_7_definite_and_possible_losses_are_separate_sections() {
    let d = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let input = d.path().join("in.json");
    // `?/*` is translated as `*/*`, which loses `acme/web` definitely (the
    // source's `?` matches one-character owners only; `x/app` it matches,
    // so the host is not emptied); `gnome/ap?` is a possible loss only.
    std::fs::write(
        &input,
        r#"{"connections": {"gh": {"type": "github", "repos": ["acme/web", "x/app"],
          "exclude": {"repos": ["?/*", "gnome/ap?"]}}}}"#,
    )
    .unwrap();
    let ans = d.path().join("answers.toml");
    std::fs::write(
        &ans,
        "[github.gh]\norgs.acme = 1\norgs.x = 2\norgs.gnome = 3\naccept_wider_listing = true\n",
    )
    .unwrap();
    let out = d.path().join("out");
    let r = Command::new(env!("CARGO_BIN_EXE_lanternfish-daemon"))
        .args(["import-sourcebot", "--input"])
        .arg(&input)
        .arg("--out")
        .arg(&out)
        .arg("--answers")
        .arg(&ans)
        .output()
        .unwrap();
    let report = std::fs::read_to_string(out.join("import-report.md"))
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&r.stderr)));
    // Possible losses are gaps (round 6, review 5 item E): exit 2.
    assert_eq!(r.status.code(), Some(2), "{report}");
    let find = |needle: &str| {
        report
            .find(needle)
            .unwrap_or_else(|| panic!("no {needle:?} in:\n{report}"))
    };
    // Round 5, review item 7: one plain header line says which version the
    // matching was verified against.
    let header = report.split("\n\n").nth(1).unwrap_or_default();
    assert!(
        header.contains("as Sourcebot v5.1.16 matches them")
            && header.contains("Sourcebot v6.x is closed source and its matching is unverified"),
        "{header}"
    );
    let definite = find("(definite false negatives");
    let possible = find("(possible false negatives");
    let def_item = find("/connections/gh/exclude/repos/0");
    let pos_item = find("/connections/gh/exclude/repos/1");
    // Each item sits under its own heading, and not under the other one.
    let under =
        |item: usize, own: usize, other: usize| own < item && !(own < other && other < item);
    assert!(under(def_item, definite, possible), "{report}");
    assert!(under(pos_item, possible, definite), "{report}");
}

// ---- the case rule ----------------------------------------------------------

/// Case is never assumed: `acme/web` (letters) is no longer EXACT on GitHub;
/// it is named, through the connection's letter-case item, which lists its
/// pointer. A letterless pattern stays EXACT.
#[test]
fn r2_case_rule_letters_make_an_exclusion_inexact() {
    let p = github_excl(r#""acme/web", "42/7""#);
    assert_eq!(refusal_code(&p), 0);
    let own = at(&p, "gh", GH_EXCL).unwrap();
    assert!(!own.text.contains("translated exactly:"), "{own:#?}");
    let case = p
        .items
        .iter()
        .find(|i| {
            i.conn.as_deref() == Some("gh")
                && class(i) == "PossibleFalseNegative"
                && i.text.contains("letter case")
        })
        .unwrap_or_else(|| panic!("no letter-case item: {:#?}", p.items));
    assert!(case.text.contains(&format!("{GH_EXCL}.")), "{}", case.text);
    let exact = at(&p, "gh", "/connections/gh/exclude/repos/1").unwrap();
    assert!(exact.text.contains("translated exactly:"), "{exact:#?}");
}

/// The kinds with exclusions: (type, label, connection body, exclude key).
const KINDS: [(&str, &str, &str, &str); 6] = [
    ("github", "gh", r#""orgs": ["acme", "42"]"#, "repos"),
    (
        "gitea",
        "tea",
        r#""url": "https://gitea.corp.test", "orgs": ["acme", "42"]"#,
        "repos",
    ),
    (
        "gitlab",
        "gl",
        r#""url": "https://gl.corp.test", "all": true"#,
        "projects",
    ),
    (
        "gerrit",
        "review",
        r#""url": "https://review.corp.test""#,
        "projects",
    ),
    (
        "bitbucket",
        "bb",
        r#""deploymentType": "cloud", "workspaces": ["acme"]"#,
        "repos",
    ),
    (
        "azuredevops",
        "ado",
        r#""deploymentType": "cloud", "token": {"env": "T"}, "orgs": ["contoso"]"#,
        "repos",
    ),
];

fn answers(t: &str, l: &str) -> Answers {
    let mut a = Answers::default();
    let c = a.conn(t, l);
    c.accept_wider_listing = true;
    c.username = Some("lf".into());
    c.orgs = [("acme".to_string(), 1), ("42".to_string(), 2)]
        .into_iter()
        .collect();
    a
}

// ---- base globs unchanged ---------------------------------------------------

/// Grammar-valid patterns: exclusions on every kind, Gerrit selection
/// patterns, branches and tags.
const CORPUS: &[&str] = &[
    "acme/web",
    "Acme/Web",
    "acme/web-*",
    "acme/w*b",
    "a*/web",
    "ac*e/x*",
    "acme/{web,api}",
    "acme/web.v2",
    "acme",
    "acme/web/x",
    "acme/we?",
    "acme/[w]eb",
    "acme/[a-c]x",
    "acme/*",
    "*/web",
    "acme/**",
    "g*/web",
    "g*/*",
    "github.com/acme/web",
    "gitea.corp.test/acme/x",
    "gl.corp.test/platform/attic",
    "review.corp.test/platform/attic",
    "bitbucket.org/acme/x",
    "dev.azure.com/contoso/Proj/x",
    "contoso/Proj/x",
    "acme/PROJ/secret",
    "acme/web*/x",
    "web-*",
    "*",
    "{acme,g*}/web",
    "123/456",
    "1*2/3*",
    "123/{4,5}",
    "platform/**",
    "g*/a/b/c/web",
    "**/x",
    "re*/attic",
    "Proj/legacy",
    "Legacy*/x",
    "release/*",
    "v{1,2}.*",
];

/// Every generated policy string of the corpus, one line per (use, kind,
/// pattern). `tests/fixtures/sourcebot/globs.tsv` holds the same listing,
/// regenerated when the verified dialect replaced the assumed one (round
/// 4; the semantic guard is the measured rows in `sb_import_exact.rs`):
/// any change to a generated glob fails here until the listing is
/// regenerated with `SB_GLOBS_WRITE=<path>` and the diff reviewed.
fn glob_listing() -> String {
    let mut out = String::new();
    let mut line = |what: &str, pat: &str, p: &Plan| {
        let mut v = policy_strings(p);
        v.sort();
        out.push_str(&format!(
            "{what}\t{pat}\texit {}\t{}\n",
            refusal_code(p),
            v.join(" ")
        ));
    };
    for pat in CORPUS {
        for (t, l, body, key) in KINDS {
            let p = run(
                &format!(
                    r#"{{"connections": {{"{l}": {{"type": "{t}", {body},
                      "exclude": {{"{key}": ["{pat}"]}}}}}}}}"#
                ),
                &answers(t, l),
            );
            line(&format!("exclude {t}"), pat, &p);
        }
        for key in ["branches", "tags"] {
            let p = run(
                &format!(
                    r#"{{"connections": {{"gh": {{"type": "github", "orgs": ["acme", "42"],
                      "revisions": {{"{key}": ["{pat}"]}}}}}}}}"#
                ),
                &answers("github", "gh"),
            );
            line(key, pat, &p);
        }
        let p = run(
            &format!(
                r#"{{"connections": {{"review": {{"type": "gerrit", "url": "https://review.corp.test",
                  "projects": ["{pat}", "tools"]}}}}}}"#
            ),
            &answers("gerrit", "review"),
        );
        line("gerrit projects", pat, &p);
    }
    out
}

#[test]
fn base_globs_are_unchanged_for_patterns_inside_the_grammar() {
    let now = glob_listing();
    if let Ok(path) = std::env::var("SB_GLOBS_WRITE") {
        std::fs::write(path, &now).unwrap();
        return;
    }
    let before = include_str!("fixtures/sourcebot/globs.tsv");
    let diff: Vec<String> = before
        .lines()
        .zip(now.lines())
        .filter(|(a, b)| a != b)
        .map(|(a, b)| format!("before: {a}\nnow:    {b}"))
        .collect();
    assert_eq!(before.lines().count(), now.lines().count());
    assert!(
        diff.is_empty(),
        "{} lines differ:\n{}",
        diff.len(),
        diff.join("\n")
    );
}

// ---- refused constructs, generated ------------------------------------------

/// The refused constructs of the grammar, written out here (not taken from
/// the implementation), as JSON string bodies.
const REFUSED: &[&str] = &[
    "{1..3}",
    "x{1..9..2}",
    "{a..c}",
    "(web|api)",
    "web|api",
    "{web}",
    "web{}",
    "{a,}",
    "{,a}",
    "{a,{b,c}}",
    "{a/b,c}",
    "!web",
    "+(a)",
    "@(a)",
    "a\\\\b",
    "[!a]x",
    "[^a]x",
    "[]x",
    "[z-a]",
    "v2.**",
    "a b",
    "a\\u202eb",
    "a\\u200bb",
    "a\\u2067b",
    "a\\u2028b",
    "a\\u00a0b",
    "caf\\u00e9",
    "a\\tb",
    ".",
    "..",
];

/// Positions of a construct in a pattern, plus the forms that are refused
/// by position alone.
fn refused_patterns(seed: u64) -> Vec<String> {
    let mut g = seed;
    let mut next = |n: usize| {
        g = g
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((g >> 33) as usize) % n
    };
    let lead = ["acme", "42", "a*", "{web,api}"];
    let mut out = Vec::new();
    for c in REFUSED {
        let l = lead[next(lead.len())];
        out.push(match next(3) {
            0 => format!("{l}/{c}"),
            1 => format!("{c}/{l}"),
            _ => format!("{l}/x/{c}"),
        });
    }
    for l in lead {
        out.push(format!("./{l}/x"));
        out.push(format!("/{l}/x"));
        out.push(format!("{l}/x/"));
        out.push(format!("{l}//x"));
    }
    out
}

/// Every refused construct, in every position, refuses an exclusion's
/// connection on every kind (exit 2, no host), is a named false negative
/// as a branch or a tag (exit 0), refuses the connection inside an override
/// (exit 2), and refuses (pattern characters) or is a named false negative
/// (none) as a Gerrit selection entry. No policy string holds the construct.
#[test]
fn generated_refused_constructs_are_refused_everywhere() {
    let pats = refused_patterns(0x5eed_0003);
    assert!(pats.len() >= REFUSED.len() + 16);
    let kinds = KINDS;
    let mut bad = Vec::new();
    for pat in &pats {
        for (t, l, body, key) in kinds {
            let p = run(
                &format!(
                    r#"{{"connections": {{"{l}": {{"type": "{t}", {body},
                      "exclude": {{"{key}": ["{pat}"]}}}}}}}}"#
                ),
                &answers(t, l),
            );
            let ptr = format!("/connections/{l}/exclude/{key}/0");
            let ok = at(&p, l, &ptr).is_some_and(|i| class(i) == "Refused")
                && refusal_code(&p) == 2
                && p.hosts.is_empty();
            if !ok {
                bad.push(format!("exclusion {t} {pat:?}: {:?}", at(&p, l, &ptr)));
            }
        }
        for key in ["branches", "tags"] {
            let p = run(
                &format!(
                    r#"{{"connections": {{"gh": {{"type": "github", "orgs": ["acme"],
                      "revisions": {{"{key}": ["{pat}"]}}}}}}}}"#
                ),
                &answers("github", "gh"),
            );
            let ptr = format!("/connections/gh/revisions/{key}/0");
            let ok = at(&p, "gh", &ptr).is_some_and(|i| class(i) == "FalseNegative")
                && refusal_code(&p) == 0;
            if !ok {
                bad.push(format!("{key} {pat:?}: {:?}", at(&p, "gh", &ptr)));
            }
        }
        // Overrides are outside version 1: any override, in either mode,
        // refuses the connection (exit 2, no host), whatever its pattern.
        for mode in [
            r#""branches": ["dev"]"#,
            r#""mode": "replace", "branches": ["main"]"#,
        ] {
            let p = run(
                &format!(
                    r#"{{"connections": {{"gh": {{"type": "github", "orgs": ["acme"],
                      "revisions": {{"branches": ["main"], "overrides": [{{"repos": ["{pat}"], {mode}}}]}}}}}}}}"#
                ),
                &answers("github", "gh"),
            );
            let refused = p.items.iter().any(|i| {
                i.pointer == "/connections/gh/revisions/overrides/0" && class(i) == "Refused"
            });
            if !(refused && refusal_code(&p) == 2 && p.hosts.is_empty()) {
                bad.push(format!(
                    "override {mode} {pat:?}: exit {}",
                    refusal_code(&p)
                ));
            }
        }
        let p = run(
            &format!(
                r#"{{"connections": {{"review": {{"type": "gerrit", "url": "https://review.corp.test",
                  "projects": ["{pat}", "tools"]}}}}}}"#
            ),
            &answers("gerrit", "review"),
        );
        // A Gerrit selection entry with any pattern character refuses the
        // connection (version 1); one without is a named false negative.
        let ptr = "/connections/review/projects/0";
        let named = at(&p, "review", ptr).is_some_and(|i| {
            class(i) == "FalseNegative" || (class(i) == "Refused" && p.hosts.is_empty())
        });
        if !named {
            bad.push(format!(
                "gerrit selection {pat:?}: {:?}",
                at(&p, "review", ptr)
            ));
        }
        for s in policy_strings(&p) {
            if s.contains(['(', '|', '!', '\\', ' ']) || s.contains("..") {
                bad.push(format!("gerrit selection {pat:?}: policy holds {s:?}"));
            }
        }
    }
    assert!(
        bad.is_empty(),
        "{} failures:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

// ---- the choke point --------------------------------------------------------

/// Only `glob.rs` builds a policy struct, a `Pat` or a `PGlob`: every other
/// module of `sbimport` goes through `glob::policy_spec`, `glob::policy_doc`,
/// `Pat::check` and the `PGlob` constructors, which validate. This scan is
/// a second line only: the guarantee is the type of `HostPlan.policy`,
/// `out::Checked<PolicyDoc>`, which only `out::check_policy` builds, after
/// checking every string of the finished document however it was made
/// (design §10.4). Destructuring patterns (`let PolicyDoc { .. } =`) in
/// `out.rs` are not literals and are skipped.
#[test]
fn choke_point_no_module_but_glob_builds_policy_structs() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/sbimport");
    let forbidden = [
        "PolicySpec {",
        "MatchSpec {",
        "PolicyDoc {",
        "RefsSpec {",
        "DefaultSpec {",
        "Pat(",
        "PGlob(",
    ];
    let mut bad = Vec::new();
    let mut seen = 0;
    for e in std::fs::read_dir(&dir).unwrap() {
        let path = e.unwrap().path();
        if path.extension().is_none_or(|x| x != "rs") || path.ends_with("glob.rs") {
            continue;
        }
        seen += 1;
        let src = std::fs::read_to_string(&path).unwrap();
        for (n, line) in src.lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            for f in forbidden {
                // A struct literal, not a return type (`-> PolicyDoc {`).
                // Destructuring patterns are allowed in the checker only.
                let pattern = path.ends_with("out.rs")
                    && (code.trim_start().starts_with(&format!("let {f}"))
                        || code.contains(&format!("Some({f}")));
                if code.contains(f) && !code.contains(&format!("-> {f}")) && !pattern {
                    bad.push(format!("{}:{}: {f}", path.display(), n + 1));
                }
            }
        }
    }
    assert!(seen >= 10, "scanned {seen} files");
    assert!(
        bad.is_empty(),
        "bypasses of the choke point:\n{}",
        bad.join("\n")
    );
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
