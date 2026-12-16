//! Exclusions against the measured dialect (design `sb-import.md` §5.1.5,
//! "Verified dialect"): the reference matcher and the importer's own model
//! agree with every measured row the grammar accepts, every refused
//! construct has a measured reason, no generated exclusion matches less
//! than the source on any measured row (rule 2), every over-exclusion is a
//! named possible false negative, dead patterns emit nothing, and the work
//! is linear. The rows are `fixtures/sourcebot/verified-dialect.tsv`
//! (Sourcebot v5.1.16; see the README there).

use std::collections::BTreeMap;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use lanternfish_daemon::sbimport::glob::{Pat, source_matches};
use lanternfish_daemon::sbimport::{self, Answers, Class, Item, Opts, Plan};
use lanternfish_scm::model::{HostId, HostRepoId, RepoKey, RepoMeta, Visibility};
use lanternfish_scm::policy::{PolicyDoc, PolicySet};

// ---- helpers ----------------------------------------------------------------

fn run(input: &str, a: &Answers) -> Plan {
    sbimport::plan(input.as_bytes(), a, &Opts::new("/etc/lanternfish/secrets"))
        .unwrap_or_else(|e| panic!("{e}"))
}

/// The host kinds with exclusion patterns. Generic git has none in the
/// source schema, so it is not applicable here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum K {
    GitHub,
    Gitea,
    GitLab,
    Gerrit,
    Bitbucket,
    Ado,
}

const KINDS: [K; 6] = [
    K::GitHub,
    K::Gitea,
    K::GitLab,
    K::Gerrit,
    K::Bitbucket,
    K::Ado,
];

impl K {
    /// Connection label, host id, exclusion key, full-name prefixes.
    fn host(self) -> &'static str {
        match self {
            K::GitHub => "gh",
            K::Gitea => "tea",
            K::GitLab => "gl",
            K::Gerrit => "review",
            K::Bitbucket => "bb",
            K::Ado => "ado-contoso",
        }
    }
    fn label(self) -> &'static str {
        match self {
            K::Ado => "ado",
            k => k.host(),
        }
    }
    fn ptr(self, key: &str, i: usize) -> String {
        format!("/connections/{}/exclude/{key}/{i}", self.label())
    }
    fn key(self) -> &'static str {
        match self {
            K::GitLab | K::Gerrit => "projects",
            _ => "repos",
        }
    }
    /// A hostname or organization prefix a pattern might carry, which
    /// the source's string never has (a dead pattern where the depth is
    /// fixed).
    fn prefix(self) -> &'static str {
        match self {
            K::GitHub => "github.com",
            K::Gitea => "gitea.corp.test",
            K::GitLab => "gl.corp.test",
            K::Gerrit => "review.corp.test",
            K::Bitbucket => "bitbucket.org",
            K::Ado => "contoso",
        }
    }
    /// A connection selecting every repository of owners `acme` and
    /// `gnome` (Bitbucket; GitHub and Gitea also `42`), of the instance (GitLab
    /// `all`, Gerrit without `projects`), or of org `contoso` (ADO), with
    /// `exclude.<key>` = `excl` (a JSON list) and `extra` exclude keys.
    fn conn(self, excl: &str) -> (String, Answers) {
        let mut a = Answers::default();
        let c = a.conn(self.source_type(), self.label());
        c.accept_wider_listing = true;
        let body = match self {
            K::GitHub => {
                c.orgs = [
                    ("acme".to_string(), 1),
                    ("gnome".to_string(), 2),
                    ("42".to_string(), 3),
                ]
                .into_iter()
                .collect();
                format!(
                    r#""type": "github", "orgs": ["acme", "gnome", "42"], "exclude": {{"repos": {excl}}}"#
                )
            }
            K::Gitea => format!(
                r#""type": "gitea", "url": "https://gitea.corp.test", "orgs": ["acme", "gnome", "42"], "exclude": {{"repos": {excl}}}"#
            ),
            K::GitLab => format!(
                r#""type": "gitlab", "url": "https://gl.corp.test", "all": true, "exclude": {{"projects": {excl}}}"#
            ),
            K::Gerrit => {
                c.username = Some("lf".into());
                format!(
                    r#""type": "gerrit", "url": "https://review.corp.test", "exclude": {{"projects": {excl}}}"#
                )
            }
            K::Bitbucket => format!(
                r#""type": "bitbucket", "deploymentType": "cloud", "workspaces": ["acme", "gnome"], "exclude": {{"repos": {excl}}}"#
            ),
            K::Ado => format!(
                r#""type": "azuredevops", "token": {{"env": "ADO"}}, "deploymentType": "cloud", "orgs": ["contoso"], "exclude": {{"repos": {excl}}}"#
            ),
        };
        (
            format!(r#"{{"connections": {{"{}": {{{body}}}}}}}"#, self.label()),
            a,
        )
    }
    fn source_type(self) -> &'static str {
        match self {
            K::GitHub => "github",
            K::Gitea => "gitea",
            K::GitLab => "gitlab",
            K::Gerrit => "gerrit",
            K::Bitbucket => "bitbucket",
            K::Ado => "azuredevops",
        }
    }
}

/// A JSON string literal for a test pattern (the patterns here hold no
/// `"` or backslash).
fn js(s: &str) -> String {
    format!("\"{s}\"")
}

/// The exclusion's own item: the last Differs, False negative or Refused
/// item at its pointer (Gerrit adds a mapper note first).
fn excl_item<'p>(p: &'p Plan, label: &str, ptr: &str) -> Option<&'p Item> {
    p.items.iter().rfind(|i| {
        i.conn.as_deref() == Some(label)
            && i.pointer == ptr
            && matches!(
                i.class,
                Class::Differs
                    | Class::FalseNegative
                    | Class::PossibleFalseNegative
                    | Class::Refused
            )
    })
}

fn possible(i: &Item) -> bool {
    matches!(
        i.class,
        Class::FalseNegative | Class::PossibleFalseNegative | Class::Refused
    ) && i
        .text
        .contains("may exclude more repositories than the source")
}

/// The item that names exclusion `ptr` as a possible loss: its own item,
/// or the connection's letter-case item that lists its pointer.
fn naming<'p>(p: &'p Plan, label: &str, ptr: &str) -> Option<&'p Item> {
    if let Some(it) = excl_item(p, label, ptr).filter(|i| possible(i)) {
        return Some(it);
    }
    p.items.iter().find(|i| {
        i.conn.as_deref() == Some(label)
            && i.class == Class::PossibleFalseNegative
            && possible(i)
            && (i.text.contains(&format!("{ptr},")) || i.text.contains(&format!("{ptr}.")))
    })
}

/// The policy that each path stops at on one host, through the real
/// policy matcher (the set compiled once).
struct Eval {
    set: PolicySet,
    host: String,
}

impl Eval {
    fn new(p: &Plan, host: &str) -> Option<Self> {
        let h = p.host(host)?;
        Some(Self {
            set: PolicySet::compile(&h.policy).unwrap(),
            host: host.to_string(),
        })
    }
    /// Only the host's `sb-excluded` policy (and the default): what the
    /// exclusions match, whatever the selection.
    fn exclusions_only(p: &Plan, host: &str) -> Option<Self> {
        let h = p.host(host)?;
        let mut doc: PolicyDoc = (*h.policy).clone();
        doc.policy.retain(|s| s.name == "sb-excluded");
        Some(Self {
            set: PolicySet::compile(&doc).unwrap(),
            host: host.to_string(),
        })
    }
    fn stops_at(&self, path: &str) -> String {
        let m = RepoMeta {
            key: RepoKey::new(
                HostId::new(&self.host).unwrap(),
                HostRepoId::new(path).unwrap_or_else(|_| HostRepoId::new("1").unwrap()),
            ),
            repo_id: format!("{}/{path}", self.host),
            clone_url: String::new(),
            default_branch: Some("refs/heads/main".into()),
            visibility: Visibility::Private,
            archived: false,
            disabled: false,
            fork_of: None,
            repository_access_private: false,
            guest_audience: Default::default(),
            etag: None,
            updated_at: None,
        };
        self.set.select(&m).name.clone()
    }
    fn excluded(&self, path: &str) -> bool {
        self.stops_at(path) == "sb-excluded"
    }
}

// ---- the reference matcher (test only) --------------------------------------

/// The source's dialect as measured (Sourcebot v5.1.16: micromatch 4.0.8
/// `isMatch` with no options), for the patterns the importer's grammar
/// accepts. Written independently of `glob::source_matches`; both must
/// agree with every measured row the grammar accepts:
/// - text equal to the pattern matches;
/// - `{a,b}` alternatives (one level);
/// - `*` any run within a segment, not empty when it is the whole last
///   segment; a pattern ending in `*` takes one trailing `/`;
/// - `?` one UTF-16 unit; `[…]` one unit of a positive class;
/// - `**` (a whole segment): zero or more segments, none starting with `.`;
/// - a segment of the pattern starting with `*` or `?` never matches a
///   segment starting with `.`, and no segment with a wildcard matches a
///   segment `.` or `..`;
/// - letter case is significant.
mod refm {
    fn braces(p: &str) -> Vec<String> {
        match (p.find('{'), p.find('}')) {
            (Some(a), Some(b)) if a < b => p[a + 1..b]
                .split(',')
                .map(|alt| format!("{}{alt}{}", &p[..a], &p[b + 1..]))
                .flat_map(|x| braces(&x))
                .collect(),
            _ => vec![p.to_string()],
        }
    }

    pub fn matches(p: &str, text: &str) -> bool {
        if p == text {
            return true;
        }
        let dot: Vec<bool> = p
            .split('/')
            .map(|s| s.starts_with('*') || s.starts_with('?'))
            .collect();
        let mut texts = vec![text];
        if p.ends_with('*') {
            texts.extend(text.strip_suffix('/'));
        }
        texts.iter().any(|t| {
            let ts: Vec<Vec<u16>> = t.split('/').map(|s| s.encode_utf16().collect()).collect();
            braces(p).iter().any(|alt| {
                let ps: Vec<&str> = alt.split('/').collect();
                segs(&ps, &dot, &ts)
            })
        })
    }

    const DOT: u16 = b'.' as u16;

    fn segs(p: &[&str], dot: &[bool], t: &[Vec<u16>]) -> bool {
        match p.split_first() {
            None => t.is_empty(),
            Some((&"**", rest)) => (0..=t.len()).any(|k| {
                t[..k].iter().all(|s| s.first() != Some(&DOT)) && segs(rest, &dot[1..], &t[k..])
            }),
            Some((s, rest)) => {
                !t.is_empty()
                    && !(dot[0] && t[0].first() == Some(&DOT))
                    && !(rest.is_empty() && *s == "*" && t[0].is_empty())
                    && !(s.contains(['*', '?', '[']) && (t[0] == [DOT] || t[0] == [DOT, DOT]))
                    && seg(s.as_bytes(), &t[0])
                    && segs(rest, &dot[1..], &t[1..])
            }
        }
    }

    fn seg(p: &[u8], s: &[u16]) -> bool {
        match p.first() {
            None => s.is_empty(),
            Some(b'*') => seg(&p[1..], s) || (!s.is_empty() && seg(p, &s[1..])),
            Some(b'?') => !s.is_empty() && seg(&p[1..], &s[1..]),
            Some(b'[') => {
                let close = 1 + p[1..].iter().position(|&b| b == b']').unwrap();
                let Some(&c) = s.first() else { return false };
                let class = &p[1..close];
                let mut hit = false;
                let mut i = 0;
                while i < class.len() {
                    if i + 2 < class.len() && class[i + 1] == b'-' {
                        hit |= u16::from(class[i]) <= c && c <= u16::from(class[i + 2]);
                        i += 3;
                    } else {
                        hit |= u16::from(class[i]) == c;
                        i += 1;
                    }
                }
                hit && seg(&p[close + 1..], &s[1..])
            }
            Some(&a) => s.first() == Some(&u16::from(a)) && seg(&p[1..], &s[1..]),
        }
    }
}

// ---- the measured rows ------------------------------------------------------

/// One measured row.
struct Row {
    kind: &'static str,
    pattern: &'static str,
    text: &'static str,
    result: &'static str,
}

fn measured() -> Vec<Row> {
    let data = include_str!("fixtures/sourcebot/verified-dialect.tsv");
    let mut out = Vec::new();
    for line in data.lines().skip(1) {
        let f: Vec<&'static str> = line.split('\t').collect();
        assert_eq!(f.len(), 8, "malformed row: {line:?}");
        assert_eq!(
            f[5], "micromatch@4.0.8+picomatch@2.3.2+braces@3.0.3",
            "{line}"
        );
        assert_eq!(f[6], "none (isMatch(text, configArray))", "{line}");
        out.push(Row {
            kind: f[0],
            pattern: f[1],
            text: f[2],
            result: f[3],
        });
    }
    assert_eq!(out.len(), 564, "the measured file is complete");
    out
}

/// A row's pattern list: a `json:[...]` list, or one pattern. The JSON
/// lists in the file hold plain strings without escapes.
fn row_patterns(p: &str) -> Vec<String> {
    match p.strip_prefix("json:[") {
        Some(rest) => {
            let inner = rest.strip_suffix(']').unwrap();
            if inner.is_empty() {
                return Vec::new();
            }
            inner
                .split(',')
                .map(|s| {
                    assert!(s.starts_with('"') && s.ends_with('"') && !s.contains('\\'));
                    s[1..s.len() - 1].to_string()
                })
                .collect()
        }
        None => vec![p.to_string()],
    }
}

/// The grammar-checked patterns of a row, or `None` when any is refused
/// (an empty list has none and is accepted).
fn accepted(r: &Row) -> Option<Vec<Pat>> {
    row_patterns(r.pattern)
        .iter()
        .map(|p| Pat::check(p).ok())
        .collect()
}

/// Every measured row whose patterns the grammar accepts agrees with the
/// reference matcher and with the importer's own model
/// (`glob::source_matches`); every row the library errored or timed out on
/// is refused by the grammar.
#[test]
fn reference_matches_every_accepted_measured_row() {
    let rows = measured();
    let (mut accepted_n, mut refused_n) = (0, 0);
    let mut bad = Vec::new();
    for r in &rows {
        let Some(pats) = accepted(r) else {
            refused_n += 1;
            continue;
        };
        accepted_n += 1;
        let want = match r.result {
            "match" => true,
            "nomatch" => false,
            other => {
                bad.push(format!(
                    "accepted, but the library said {other}: {} {:?}",
                    r.pattern, r.text
                ));
                continue;
            }
        };
        let reference = pats.iter().any(|p| refm::matches(p.as_str(), r.text));
        let model = pats.iter().any(|p| source_matches(p, r.text, false));
        if reference != want {
            bad.push(format!(
                "reference says {reference}: {} {} {:?} {}",
                r.kind, r.pattern, r.text, r.result
            ));
        }
        if model != want {
            bad.push(format!(
                "source_matches says {model}: {} {} {:?} {}",
                r.kind, r.pattern, r.text, r.result
            ));
        }
    }
    eprintln!("{accepted_n} rows accepted by the grammar, {refused_n} refused");
    assert!(
        accepted_n >= 250 && refused_n >= 250,
        "{accepted_n} / {refused_n}"
    );
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Every construct the grammar refuses, with the measured row that shows
/// why (design §5.1.5, "Refused constructs"). Each example is refused, and
/// each cited row is in the measured file with the cited result.
#[test]
fn every_refused_construct_has_a_measured_reason() {
    // (construct, an example the grammar refuses, the measured pattern,
    // text and result that show the reason)
    let table: &[(&str, &str, &str, &str, &str)] = &[
        (
            "[!...] is a class holding !, not a negation",
            "acme/[!a]x",
            "acme/[!a]x",
            "acme/bx",
            "nomatch",
        ),
        (
            "[^...] negation (refused to keep classes positive-only)",
            "acme/[^x]b",
            "a/[^x]b/c",
            "a/.b/c",
            "match",
        ),
        (
            "{m..n} compiles to a character class, not a range",
            "acme/{1..10}",
            "acme/{1..10}",
            "acme/5",
            "nomatch",
        ),
        (
            "{m..n..s} step ranges",
            "acme/{1..10..3}",
            "acme/{1..10..3}",
            "acme/7",
            "nomatch",
        ),
        (
            "a bare | splits the whole pattern",
            "acme/web|api",
            "acme/web|api",
            "api",
            "match",
        ),
        (
            "a backslash is an escape or a regex class",
            "acme\\web",
            "acme\\web",
            "acme_eb",
            "match",
        ),
        (
            "a leading ! negates the item (excludes almost everything)",
            "!acme/web",
            "!acme/web",
            "other/x",
            "match",
        ),
        (
            "extglobs, which also ignore the dot rule",
            "acme/!(x)",
            "acme/!(x)",
            "acme/.github",
            "match",
        ),
        (
            "a single-alternative brace is literal",
            "acme/{x}",
            "acme/{x}",
            "acme/x",
            "nomatch",
        ),
        (
            "an empty brace is literal",
            "acme/{}",
            "acme/{}",
            "acme/",
            "nomatch",
        ),
        (
            "a leading / never matches a host string",
            "/acme/web",
            "/acme/web",
            "acme/web",
            "nomatch",
        ),
        (
            ". and .. segments are literal",
            "acme/../web",
            "acme/../web",
            "web",
            "nomatch",
        ),
        (
            "the empty pattern throws for the whole list",
            "",
            "json:[\"\"]",
            "acme/web",
            "error:Expected pattern to be a non-empty string",
        ),
        (
            "many stars backtrack exponentially",
            "o/a*b*c*d*e*",
            "a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*b",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "timeout>10s",
        ),
        (
            "** touching other text is a plain *",
            "acme/**x",
            "acme/**x",
            "acme/a/x",
            "nomatch",
        ),
        (
            "a leading ./ is stripped (refused as surprising)",
            "./acme/web",
            "./acme/web",
            "acme/web",
            "match",
        ),
        (
            "parentheses group alternatives",
            "acme/(web|api)",
            "acme/(web|api)",
            "acme/api",
            "match",
        ),
        (
            "non-ASCII: case and normalization are by UTF-16 unit",
            "\u{c4}rger/x",
            "\u{c4}rger/x",
            "\u{e4}rger/x",
            "nomatch",
        ),
    ];
    let rows = measured();
    let mut bad = Vec::new();
    for (what, example, pat, text, result) in table {
        if Pat::check(example).is_ok() {
            bad.push(format!("{what}: {example:?} is accepted"));
        }
        let found = rows
            .iter()
            .find(|r| r.pattern == *pat && r.text == *text)
            .map(|r| r.result);
        if found != Some(*result) {
            bad.push(format!("{what}: row {pat:?} {text:?} is {found:?}"));
        }
    }
    // Patterns over 65,536 characters throw; the grammar stops at 512.
    assert!(
        rows.iter()
            .any(|r| r.result.starts_with("error:Input length"))
    );
    assert!(Pat::check(&"a".repeat(513)).is_err());
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

// ---- the importer against the measured rows ---------------------------------

/// How a measured repository row applies to a host kind: the lanternfish
/// path the source's text stands for, and the exclusion key, or `None`
/// when the text cannot be that kind's source string (a skipped text).
fn as_kind(k: K, kind: &str, text: &str) -> Option<(String, &'static str)> {
    let segs: Vec<&str> = text.split('/').collect();
    let name = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    let plain = kind == "repo";
    match k {
        K::GitHub | K::Gitea => (plain && segs.len() == 2 && segs.iter().all(|s| name(s)))
            .then(|| (text.to_string(), "repos")),
        K::GitLab => ((plain || kind == "repo:gitlab")
            && (2..=21).contains(&segs.len())
            && segs.iter().all(|s| name(s) && !s.starts_with('-')))
        .then(|| (text.to_string(), "projects")),
        K::Gerrit => ((plain || kind == "repo:gerrit")
            && segs
                .iter()
                .all(|s| !s.is_empty() && *s != "." && *s != "..")
            && !text.contains('\\')
            && !text.chars().any(char::is_control))
        .then(|| (text.to_string(), "projects")),
        K::Bitbucket => ((plain || kind == "repo:bitbucket-cloud")
            && segs.len() == 3
            && segs.iter().all(|s| name(s)))
        .then(|| (format!("{}/{}", segs[0], segs[2]), "repos")),
        K::Ado => {
            let ado = |s: &str| {
                !s.is_empty()
                    && !s.starts_with('.')
                    && !s.contains("..")
                    && !s.chars().any(|c| c.is_control() || c == '\\' || c == '%')
            };
            if kind == "repo:ado-project" {
                ado(text).then(|| (format!("{text}/repo"), "projects"))
            } else {
                ((plain || kind == "repo:ado") && segs.len() == 2 && segs.iter().all(|s| ado(s)))
                    .then(|| (text.to_string(), "repos"))
            }
        }
    }
}

/// A connection of kind `k` with `excl` under exclusion key `key`.
fn conn_with(k: K, key: &str, excl: &str) -> (String, Answers) {
    let (cfg, a) = k.conn(excl);
    if key == k.key() {
        return (cfg, a);
    }
    // Azure DevOps projects.
    (
        cfg.replace(r#""exclude": {"repos""#, r#""exclude": {"projects""#),
        a,
    )
}

/// Rule 2 and the report against the measured rows: on every kind whose
/// source string a row's text can be, a measured match is excluded by the
/// generated policy; an exclusion of a measured nomatch is named as a
/// possible false negative; an EXACT exclusion excludes exactly the
/// measured matches.
#[test]
fn generated_exclusions_hold_on_every_measured_row() {
    let rows = measured();
    let mut plans: BTreeMap<(usize, String, &'static str), Plan> = BTreeMap::new();
    let (mut checked, mut skipped, mut matches) = (0, 0, 0);
    let mut bad = Vec::new();
    for r in rows.iter().filter(|r| r.kind.starts_with("repo")) {
        let Some(pats) = accepted(r) else { continue };
        if pats.len() != 1 {
            continue;
        }
        let want = r.result == "match";
        let mut any = false;
        for (ki, k) in KINDS.iter().enumerate() {
            let Some((path, key)) = as_kind(*k, r.kind, r.text) else {
                continue;
            };
            any = true;
            let p = plans
                .entry((ki, r.pattern.to_string(), key))
                .or_insert_with(|| {
                    let (cfg, a) = conn_with(*k, key, &format!("[{}]", js(r.pattern)));
                    run(&cfg, &a)
                });
            let Some(e) = Eval::exclusions_only(p, k.host()) else {
                // Refused: nothing of the connection is indexed.
                continue;
            };
            checked += 1;
            matches += usize::from(want);
            let excluded = e.excluded(&path);
            let ptr = format!("/connections/{}/exclude/{key}/0", k.label());
            if want && !excluded {
                bad.push(format!(
                    "widens: {k:?} {} {:?} ({path}) not excluded",
                    r.pattern, r.text
                ));
            }
            let own = excl_item(p, k.label(), &ptr);
            if excluded && !want && naming(p, k.label(), &ptr).is_none() {
                bad.push(format!(
                    "unnamed over-exclusion: {k:?} {} {:?}: {own:?}",
                    r.pattern, r.text
                ));
            }
            let exact = own.is_some_and(|i| i.text.contains("translated exactly:"));
            if exact && excluded != want {
                bad.push(format!(
                    "EXACT but differs: {k:?} {} {:?}",
                    r.pattern, r.text
                ));
            }
        }
        skipped += usize::from(!any);
    }
    eprintln!(
        "{checked} (kind, row) pairs checked, {matches} measured matches, {skipped} rows fit no kind"
    );
    assert!(checked >= 300 && matches >= 150, "{checked} / {matches}");
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

// ---- regressions ------------------------------------------------------------

/// Assert that exclusion `i` of the connection is a possible false negative
/// (or a refusal that says so) and the plan's exit code.
fn assert_possible(p: &Plan, k: K, i: usize, exit: i32) {
    let ptr = k.ptr(k.key(), i);
    let it = naming(p, k.label(), &ptr)
        .unwrap_or_else(|| panic!("{k:?} {ptr}: not named: {:#?}", p.items));
    assert!(
        it.text.contains(&format!("host {}", k.host())),
        "{k:?}: the generated globs are shown: {}",
        it.text
    );
    assert_eq!(refusal_code(p), exit, "{k:?} {ptr}");
}

/// Gerrit names are compared case-sensitively by the source and the
/// generated policy keeps case there: `platform/Attic` excludes
/// `platform/Attic` only, and the exclusion is EXACT.
#[test]
fn gerrit_exclusions_keep_letter_case() {
    let mut a = Answers::default();
    let c = a.conn("gerrit", "review");
    c.accept_wider_listing = true;
    c.username = Some("lf".into());
    let p = run(
        r#"{"connections": {"review": {"type": "gerrit", "url": "https://review.corp.test",
          "projects": ["platform/attic", "platform/Attic"], "exclude": {"projects": ["platform/Attic"]}}}}"#,
        &a,
    );
    assert_eq!(refusal_code(&p), 0, "{:#?}", p.items);
    let it = excl_item(&p, "review", &K::Gerrit.ptr("projects", 0)).unwrap();
    assert!(it.text.contains("translated exactly:"), "{}", it.text);
    let e = Eval::new(&p, "review").unwrap();
    assert!(e.excluded("platform/Attic"));
    assert!(!e.excluded("platform/attic"));
}

/// GitHub keeps ignoring case (lanternfish's owner is the configured
/// spelling): a lettered exclusion is named in the letter-case item with
/// the real condition.
#[test]
fn github_letter_case_item_names_the_condition() {
    let (cfg, a) = K::GitHub.conn(r#"["acme/web"]"#);
    let p = run(&cfg, &a);
    assert_possible(&p, K::GitHub, 0, 0);
    let it = naming(&p, "gh", &K::GitHub.ptr("repos", 0)).unwrap();
    assert!(
        it.text
            .contains("differs from the pattern only in letter case"),
        "{}",
        it.text
    );
    let e = Eval::exclusions_only(&p, "gh").unwrap();
    assert!(e.excluded("acme/web") && e.excluded("Acme/Web"));
}

/// `?` is translated as `*` (`acme/we?` skips `acme/webapp`). Named on
/// every kind, exit 0.
#[test]
fn question_mark_is_named() {
    for k in KINDS {
        let pat = match k {
            K::Ado => "Proj/we?",
            K::Bitbucket => "acme/*/we?",
            _ => "acme/we?",
        };
        let (cfg, a) = k.conn(&format!("[{}]", js(pat)));
        let p = run(&cfg, &a);
        assert_possible(&p, k, 0, 0);
        let it = excl_item(&p, k.label(), &k.ptr(k.key(), 0)).unwrap();
        assert!(
            it.text.contains("? is translated as *"),
            "{k:?}: {}",
            it.text
        );
    }
    let (cfg, a) = K::Gitea.conn(r#"["acme/we?"]"#);
    let p = run(&cfg, &a);
    let e = Eval::new(&p, "tea").unwrap();
    assert!(e.excluded("acme/webapp") && !refm::matches("acme/we?", "acme/webapp"));
}

/// `[…]` is translated as `*` (`acme/[w]eb` skips `acme/deb`). Named on
/// every kind, exit 0.
#[test]
fn class_is_named() {
    for k in KINDS {
        let pat = match k {
            K::Ado => "Proj/[w]eb",
            K::Bitbucket => "acme/*/[w]eb",
            _ => "acme/[w]eb",
        };
        let (cfg, a) = k.conn(&format!("[{}]", js(pat)));
        let p = run(&cfg, &a);
        assert_possible(&p, k, 0, refusal_code(&p));
        let it = excl_item(&p, k.label(), &k.ptr(k.key(), 0)).unwrap();
        assert!(
            it.text.contains("[ ] is translated as *"),
            "{k:?} {pat}: {}",
            it.text
        );
    }
    let (cfg, a) = K::Gitea.conn(r#"["acme/[w]eb"]"#);
    let p = run(&cfg, &a);
    assert_eq!(refusal_code(&p), 0);
    let e = Eval::new(&p, "tea").unwrap();
    assert!(e.excluded("acme/deb") && !refm::matches("acme/[w]eb", "acme/deb"));
}

/// `*` never crosses `/` (measured), so nothing spans any more: GitLab
/// `g*/a/b/c/web` is EXACT and does not touch `acme/a/b/c/web`.
#[test]
fn star_stays_within_a_segment() {
    let mut a = Answers::default();
    a.conn("gitlab", "gl").accept_wider_listing = true;
    let p = run(
        r#"{"connections": {"gl": {"type": "gitlab", "url": "https://gl.corp.test",
          "groups": ["acme"], "exclude": {"projects": ["g*/a/b/c/web"]}}}}"#,
        &a,
    );
    assert_eq!(refusal_code(&p), 0);
    let it = excl_item(&p, "gl", &K::GitLab.ptr("projects", 0)).unwrap();
    assert!(it.text.contains("translated exactly:"), "{}", it.text);
    let e = Eval::new(&p, "gl").unwrap();
    assert!(!e.excluded("acme/a/b/c/web"));
}

/// A leading wildcard over-excludes dot names (`acme/*` also skips
/// `acme/.github`, which the source keeps): named on every kind that
/// indexes dot names.
#[test]
fn leading_wildcard_dot_names_are_named() {
    for k in [K::GitHub, K::Gitea, K::GitLab, K::Gerrit] {
        let (cfg, a) = k.conn(r#"["acme/*"]"#);
        let p = run(&cfg, &a);
        let ptr = k.ptr(k.key(), 0);
        let own = excl_item(&p, k.label(), &ptr).unwrap();
        assert_eq!(own.class, Class::Differs, "{k:?}: {own:?}");
        assert!(
            own.text.contains("names starting with a dot"),
            "{k:?}: {}",
            own.text
        );
        let it = p
            .items
            .iter()
            .find(|i| {
                i.conn.as_deref() == Some(k.label())
                    && i.class == Class::PossibleFalseNegative
                    && i.text.contains("starts with a dot")
                    && i.text.contains(&ptr)
            })
            .unwrap_or_else(|| panic!("{k:?}: {:#?}", p.items));
        assert!(it.text.contains("acme/.github"), "{k:?}: {}", it.text);
        let e = Eval::new(&p, k.host()).unwrap();
        assert!(e.excluded("acme/.github") && !refm::matches("acme/*", "acme/.github"));
    }
}

/// Patterns that can never match the source's string emit nothing and say
/// the pattern is dead: a hostname or organization prefix where the depth
/// is fixed, and a two-part Bitbucket Cloud pattern (the source's string is
/// `workspace/PROJECTKEY/slug`).
#[test]
fn dead_patterns_exclude_nothing_and_are_named() {
    let cases: &[(K, &str, &str)] = &[
        (K::GitHub, "github.com/acme/web", "acme/web"),
        (K::Gitea, "gitea.corp.test/acme/x", "acme/x"),
        (K::Bitbucket, "bitbucket.org/acme/KEY/x", "acme/x"),
        (K::Bitbucket, "acme/x", "acme/x"),
        (K::Bitbucket, "acme/*", "acme/x"),
        (K::Ado, "contoso/Proj/x", "Proj/x"),
        (K::Ado, "dev.azure.com/contoso/Proj/x", "Proj/x"),
    ];
    for &(k, pat, path) in cases {
        let (cfg, a) = k.conn(&format!("[{}]", js(pat)));
        let p = run(&cfg, &a);
        assert_eq!(refusal_code(&p), 0, "{k:?} {pat}: {:#?}", p.items);
        let it = p
            .items
            .iter()
            .find(|i| i.pointer == k.ptr(k.key(), 0))
            .unwrap();
        assert_eq!(it.class, Class::NotTranslated, "{k:?} {pat}: {it:#?}");
        assert!(it.text.contains("dead pattern"), "{}", it.text);
        let e = Eval::new(&p, k.host()).unwrap();
        assert!(!e.excluded(path), "{k:?} {pat}");
        let h = p.host(k.host()).unwrap();
        assert!(
            !h.policy.policy.iter().any(|s| s.name == "sb-excluded"),
            "{k:?} {pat}: nothing is excluded"
        );
    }
    // The three-part Bitbucket form is translated with the project dropped.
    let (cfg, a) = K::Bitbucket.conn(r#"["acme/*/x"]"#);
    let p = run(&cfg, &a);
    let e = Eval::new(&p, "bb").unwrap();
    assert!(e.excluded("acme/x") && !e.excluded("acme/y"));
}

/// The source always drops All-Avatars and All-Archived-Projects on Gerrit
/// (besides All-Projects and All-Users, which lanternfish's hard exclusion
/// covers): the generated policy excludes them by exact name.
#[test]
fn gerrit_source_dropped_projects_are_excluded() {
    let mut a = Answers::default();
    let c = a.conn("gerrit", "review");
    c.accept_wider_listing = true;
    c.username = Some("lf".into());
    let p = run(
        r#"{"connections": {"review": {"type": "gerrit", "url": "https://review.corp.test"}}}"#,
        &a,
    );
    let e = Eval::new(&p, "review").unwrap();
    for n in ["All-Avatars", "All-Archived-Projects"] {
        assert!(e.excluded(n), "{n}");
    }
    for n in ["all-avatars", "All-Avatars-2", "platform/All-Avatars"] {
        assert!(!e.excluded(n), "{n}");
    }
}

/// Azure DevOps patterns have no organization part (the source matches
/// `project/repo`): each applies to every organization of the connection.
#[test]
fn ado_patterns_apply_to_every_organization() {
    let mut a = Answers::default();
    a.conn("azuredevops", "ado").accept_wider_listing = true;
    let p = run(
        r#"{"connections": {"ado": {"type": "azuredevops", "token": {"env": "ADO"}, "deploymentType": "cloud",
          "orgs": ["contoso", "fabrikam"], "exclude": {"repos": ["Proj/legacy"], "projects": ["Attic"]}}}}"#,
        &a,
    );
    assert_eq!(refusal_code(&p), 0, "{:#?}", p.items);
    for host in ["ado-contoso", "ado-fabrikam"] {
        let e = Eval::new(&p, host).unwrap();
        assert!(e.excluded("Proj/legacy") && e.excluded("Attic/x"), "{host}");
        assert!(
            !e.excluded("Proj/Legacy") && !e.excluded("attic/x"),
            "{host}"
        );
    }
}

/// Run `plan` in a thread and fail at `limit` instead of waiting for it.
fn plan_within(input: String, a: Answers, limit: Duration) -> Plan {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let p = sbimport::plan(input.as_bytes(), &a, &Opts::new("/etc/lanternfish/secrets"));
        let _ = tx.send(p.map_err(|e| e.to_string()));
    });
    let t = Instant::now();
    match rx.recv_timeout(limit) {
        Ok(p) => p.unwrap_or_else(|e| panic!("{e}")),
        Err(_) => panic!("plan() did not finish within {limit:?} ({:?})", t.elapsed()),
    }
}

/// The work is bounded. The reviewer's hostile input (100 Gerrit
/// selections and 30 long literal exclusions, about 30 KB), a star-heavy
/// exclusion (refused by the grammar: more than four stars) and a deep
/// literal GitLab selection against `**`-heavy exclusions, all finish well
/// within the limit in a debug build.
#[test]
fn hostile_input_is_time_bounded() {
    let sel: Vec<String> = (0..100).map(|i| js(&format!("p{i}/a/b/c"))).collect();
    let long: Vec<String> = (0..30)
        .map(|i| {
            let segs: Vec<String> = (0..60).map(|j| format!("s{i}x{j}")).collect();
            js(&segs.join("/"))
        })
        .collect();
    let deep: Vec<String> = (0..60)
        .map(|i| {
            let segs: Vec<String> = (0..120).map(|j| format!("{}", (i + j) % 7)).collect();
            js(&format!("g{i}/{}", segs.join("/")))
        })
        .collect();
    let stars = js(&format!(
        "o/{}",
        ('a'..='z').map(|c| format!("{c}*")).collect::<String>()
    ));
    let input = format!(
        r#"{{"connections": {{
          "review": {{"type": "gerrit", "url": "https://review.corp.test",
            "projects": [{}], "exclude": {{"projects": [{}]}}}},
          "gl": {{"type": "gitlab", "url": "https://gl.corp.test",
            "projects": [{}], "exclude": {{"projects": ["**/1/**/2/**/3/**/4", "*1*2*/x/**"]}}}},
          "stars": {{"type": "github", "repos": ["acme/x"], "exclude": {{"repos": [{stars}]}}}}
        }}}}"#,
        sel.join(", "),
        long.join(", "),
        deep.join(", "),
    );
    assert!(input.len() > 28_000, "{}", input.len());
    let mut a = Answers::default();
    for (t, n) in [("gerrit", "review"), ("gitlab", "gl"), ("github", "stars")] {
        let c = a.conn(t, n);
        c.accept_wider_listing = true;
        c.username = Some("lf".into());
        c.orgs = [("acme".to_string(), 1)].into_iter().collect();
    }
    let t = Instant::now();
    let p = plan_within(input, a, Duration::from_secs(20));
    eprintln!("plan() took {:?}", t.elapsed());
    assert!(p.host("stars").is_none());
    assert!(p.host("review").is_some() && p.host("gl").is_some());
}

/// Config-derived text in exclusion items passes the echo check. A bidi
/// control in a selection pattern or an exclusion never reaches an item:
/// the selection is a named false negative, the exclusion refuses the
/// connection (the grammar), and no item holds the character.
#[test]
fn exclusion_items_are_echo_safe() {
    let mut a = Answers::default();
    let c = a.conn("gerrit", "review");
    c.accept_wider_listing = true;
    c.username = Some("lf".into());
    // The JSON escape `\u202e` (RIGHT-TO-LEFT OVERRIDE), so the source file
    // holds no bidi character itself.
    let rlo = "plat\\u202eform";
    for (excl, refused) in [
        (r#""re*/at?ic", "pl*/a?""#, false),
        (r#""re*/at?ic", "RLO/a?""#, true),
    ] {
        let excl = excl.replace("RLO", rlo);
        let p = run(
            &format!(
                r#"{{"connections": {{"review": {{"type": "gerrit", "url": "https://review.corp.test",
                  "projects": ["{rlo}/x", "platform/x"],
                  "exclude": {{"projects": [{excl}]}}}}}}}}"#
            ),
            &a,
        );
        for it in &p.items {
            assert!(
                !it.text.contains('\u{202e}') && !it.pointer.contains('\u{202e}'),
                "{it:#?}"
            );
        }
        let sel = p
            .items
            .iter()
            .find(|i| i.pointer == "/connections/review/projects/0")
            .unwrap();
        assert_eq!(sel.class, Class::FalseNegative, "{sel:#?}");
        if refused {
            assert_eq!(refusal_code(&p), 2);
            assert!(p.host("review").is_none());
        } else {
            assert_eq!(refusal_code(&p), 0, "{:#?}", p.items);
            for i in 0..2 {
                let ptr = K::Gerrit.ptr("projects", i);
                assert!(
                    naming(&p, "review", &ptr).is_some(),
                    "{ptr}: {:#?}",
                    p.items
                );
            }
        }
    }
}

// ---- the exactness table ----------------------------------------------------

/// Pattern shapes across every kind with exclusions, and the outcome:
/// EXACT (a Differs item that says so), INEXACT (named as a possible false
/// negative, by its own item or the connection's letter-case item), DEAD
/// (nothing emitted, named) or REFUSED (outside the grammar: the connection
/// is refused, exit 2). Generic git has no exclusions (N/A).
#[test]
fn exactness_table() {
    #[derive(Clone, Copy, PartialEq, Debug)]
    enum O {
        E,
        I,
        D,
        R,
    }
    use O::*;
    let rows: &[(K, &str, O)] = &[
        // GitHub: owner/repo; the policy ignores case (configured owner).
        (K::GitHub, "123/456", E),
        (K::GitHub, "123/4-*", E),
        (K::GitHub, "1*2/3*", E),
        (K::GitHub, "123/{4,5}", R),
        (K::GitHub, "1.2/3_4", E),
        (K::GitHub, "acme/web", I),
        (K::GitHub, "Acme/Web", I),
        (K::GitHub, "acme/{web,api}", R),
        (K::GitHub, "*/**", R),
        (K::GitHub, "a*/**", R),
        (K::GitHub, "acme/we?", I),
        (K::GitHub, "123/4?", I),
        (K::GitHub, "123/[4-6]", I),
        (K::GitHub, "123/*", I),
        (K::GitHub, "*/456", I),
        (K::GitHub, "123/**", I),
        (K::GitHub, "123", D),
        (K::GitHub, "1/2/3", D),
        (K::GitHub, "github.com/acme/web", D),
        (K::GitHub, "acme/[!a]pi", R),
        (K::GitHub, "acme/[^a]pi", R),
        (K::GitHub, "acme/repo-{1..3}", R),
        (K::GitHub, "acme/x{1..9..2}", R),
        (K::GitHub, "acme/(web|api)", R),
        (K::GitHub, "acme/web|api", R),
        (K::GitHub, "!acme/web", R),
        (K::GitHub, "acme/!(web)", R),
        (K::GitHub, "./acme/web", R),
        (K::GitHub, "/acme/web", R),
        (K::GitHub, "acme/web/", R),
        (K::GitHub, "acme/{web}", R),
        (K::GitHub, "acme/web{}", R),
        (K::GitHub, "acme/v2.**", R),
        (K::GitHub, "acme/../web", R),
        (K::GitHub, "acme/a*b*c*d*e*", R),
        (K::GitHub, "acme/caf\\u00e9", R),
        (K::GitHub, "acme/a\\u200bb", R),
        // Gitea: owner/repo from the API's full_name; case kept.
        (K::Gitea, "core/app", E),
        (K::Gitea, "core/app-*", E),
        (K::Gitea, "core/{app,web}", R),
        (K::Gitea, "core/*", I),
        (K::Gitea, "core/old-?", I),
        (K::Gitea, "gitea.corp.test/core/app", D),
        (K::Gitea, "core/{app}", R),
        // GitLab: group/…/project, 2 to 21 segments; case kept.
        (K::GitLab, "platform/attic", E),
        (K::GitLab, "platform/sandbox-*", E),
        (K::GitLab, "g*/a/b/c/web", E),
        (K::GitLab, "gl.corp.test/platform/attic", E),
        (K::GitLab, "platform/**", I),
        (K::GitLab, "platform", D),
        (K::GitLab, "platform/(a)", R),
        // Gerrit: the project name, any depth; case kept.
        (K::Gerrit, "123", E),
        (K::Gerrit, "platform/attic", E),
        (K::Gerrit, "platform/Attic", E),
        (K::Gerrit, "*/ATTIC", I),
        (K::Gerrit, "platform/{a,b}", R),
        (K::Gerrit, "platform/{**,x}", R),
        (K::Gerrit, "platform/x{1..3}", R),
        // Bitbucket Cloud: workspace/PROJECTKEY/slug; the key is dropped.
        (K::Bitbucket, "12/*/34", E),
        (K::Bitbucket, "acme/*/x", I),
        (K::Bitbucket, "12/PROJ/34", I),
        (K::Bitbucket, "acme/x", D),
        (K::Bitbucket, "bitbucket.org/acme/KEY/x", D),
        (K::Bitbucket, "acme/{x}", R),
        // Azure DevOps: project/repo; case kept.
        (K::Ado, "Proj/legacy", E),
        (K::Ado, "Proj/*", E),
        (K::Ado, "Proj/{a,b}", R),
        (K::Ado, "{**,x}", R),
        (K::Ado, "Proj/a?", I),
        (K::Ado, "contoso/Proj/legacy", D),
        (K::Ado, "dev.azure.com/contoso/Proj/x", D),
        (K::Ado, "Proj/x|y", R),
    ];
    assert!(rows.len() >= 60);
    let mut bad = Vec::new();
    for &(k, pat, want) in rows {
        // `pat` may hold a JSON `\u` escape; it goes into the input as is.
        let (cfg, a) = k.conn(&format!("[\"{pat}\"]"));
        let p = run(&cfg, &a);
        let ptr = k.ptr(k.key(), 0);
        let own = excl_item(&p, k.label(), &ptr);
        let dead = p.items.iter().any(|i| {
            i.pointer == ptr && i.class == Class::NotTranslated && i.text.contains("dead")
        });
        let got = match own {
            _ if dead => D,
            Some(it) if it.class == Class::Refused && !possible(it) => R,
            Some(it) if it.class == Class::Differs && it.text.contains("translated exactly:") => E,
            _ if naming(&p, k.label(), &ptr).is_some() => I,
            _ => {
                bad.push(format!(
                    "{k:?} {pat}: neither EXACT, named, dead nor refused: {own:?}"
                ));
                continue;
            }
        };
        let exit = if want == R { 2 } else { 0 };
        if got != want || refusal_code(&p) != exit {
            bad.push(format!(
                "{k:?} {pat}: want {want:?}, got {got:?} (exit {}): {own:?}",
                refusal_code(&p)
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

// ---- properties -------------------------------------------------------------

/// A deterministic generator (an LCG; no new dependency).
struct Gen(u64);

impl Gen {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }
    fn pick<'a>(&mut self, v: &[&'a str]) -> &'a str {
        v[(self.next() as usize) % v.len()]
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() as usize) % n
    }
}

const WORDS: &[&str] = &[
    "acme", "gnome", "web", "api", "attic", "Web", "ATTIC", "deb", "we", "x1", "a-c", "Proj",
    "legacy", "platform", "webapp", "abc", "12", "3-4", "1.5",
];

fn gen_segment(g: &mut Gen) -> String {
    let w = g.pick(WORDS);
    match g.below(12) {
        0 => "*".into(),
        1 => "**".into(),
        2 => format!("{}*", &w[..1]),
        3 => format!("*{}", &w[w.len() - 1..]),
        4 => format!("{}?", &w[..w.len() - 1]),
        5 => format!("[{}]{}", &w[..1], &w[1..]),
        6 => format!("[a-c]{}", &w[1..]),
        7 => format!("{w}-*"),
        8 => format!("{}*{}", &w[..1], &w[w.len() - 1..]),
        _ => w.to_string(),
    }
}

fn gen_pattern(g: &mut Gen, k: K) -> String {
    let n = 1 + g.below(match k {
        K::GitLab | K::Gerrit => 4,
        K::Bitbucket => 4,
        _ => 3,
    });
    let mut segs: Vec<String> = (0..n).map(|_| gen_segment(g)).collect();
    // Half the time, a literal first segment that names a selected owner
    // (or a project, on Azure DevOps), so EXACT patterns reach paths.
    if g.below(2) == 0 {
        segs[0] = match k {
            K::Ado => g.pick(&["Proj", "Legacy", "web", "Attic"]),
            _ => g.pick(&["acme", "gnome", "Acme", "platform", "42", "42"]),
        }
        .to_string();
    }
    // Letterless owner/repo patterns (the only EXACT shapes) half the time
    // under the letterless owner.
    if segs[0] == "42" && g.below(2) == 0 {
        segs.truncate(1);
        segs.push(
            g.pick(&[
                "12", "3-4", "1.5", "125", "1*", "12*", "12?", "3-*", "1?5", "[1-3]2*",
            ])
            .to_string(),
        );
    }
    if g.below(6) == 0 {
        segs.insert(0, k.prefix().to_string());
    }
    let p = segs.join("/");
    // Stay inside the grammar's star cap (a refusal is checked elsewhere).
    if p.matches('*').count() > 4 {
        return p.replace('*', "x");
    }
    p
}

/// Repository paths inside the generated selection of `k`.
fn gen_paths(g: &mut Gen, k: K) -> Vec<String> {
    let names: &[&str] = &[
        "web", "api", "Web", "webapp", "deb", ".github", "attic", "ATTIC", "we", "x1", "a-c",
        "abc", "legacy", "Legacy", "12", "3-4", "1.5", "125",
    ];
    let mut out = Vec::new();
    for _ in 0..40 {
        let p = match k {
            K::GitHub | K::Gitea => match g.pick(&["acme", "gnome", "42"]) {
                // Letterless names under the letterless owner, so EXACT
                // patterns reach paths.
                "42" => format!("42/{}", g.pick(&["12", "3-4", "1.5", "125", "3-4.1"])),
                o => format!("{o}/{}", g.pick(names)),
            },
            K::Bitbucket => format!("{}/{}", g.pick(&["acme", "gnome"]), g.pick(names)),
            // lanternfish's Azure DevOps adapter refuses names starting
            // with a dot: such a path never exists there.
            K::Ado => format!(
                "{}/{}",
                g.pick(&["Proj", "Legacy", "web", "Attic"]),
                g.pick(names).trim_start_matches('.')
            ),
            K::GitLab => {
                let n = 2 + g.below(4);
                let mut v = vec![g.pick(&["acme", "gnome", "platform", "42"]).to_string()];
                v.extend((1..n).map(|_| g.pick(names).to_string()));
                v.join("/")
            }
            K::Gerrit => {
                let n = 1 + g.below(4);
                (0..n).map(|_| g.pick(names)).collect::<Vec<_>>().join("/")
            }
        };
        out.push(p);
    }
    out
}

/// The source strings a lanternfish path stands for on kind `k`: the path
/// itself, or on Bitbucket Cloud the path with a project key in the
/// middle (two keys stand for "some key").
fn source_strings(k: K, path: &str) -> Vec<String> {
    match (k, path.split_once('/')) {
        (K::Bitbucket, Some((ws, slug))) => ["KEY", "P1"]
            .iter()
            .map(|key| format!("{ws}/{key}/{slug}"))
            .collect(),
        _ => vec![path.to_string()],
    }
}

/// Whether the source excludes the path: the measured dialect against a
/// source string (any key, on Bitbucket).
fn source_excludes(k: K, pat: &str, path: &str) -> bool {
    source_strings(k, path)
        .iter()
        .any(|s| refm::matches(pat, s))
}

/// Run both properties over generated patterns and paths:
/// - soundness of the report: a selected path that the generated policy
///   excludes and the source does not belongs to an exclusion with a
///   possible-false-negative item;
/// - rule 2: a path the source excludes is excluded by the generated
///   policy (or the connection is refused).
///
/// Returns the violations of each property and how much each one saw.
fn properties(seed: u64, per_kind: usize) -> (Vec<String>, Vec<String>, Seen) {
    let mut g = Gen(seed);
    let (mut sound, mut rule2) = (Vec::new(), Vec::new());
    let mut seen = Seen::default();
    for k in KINDS {
        for _ in 0..per_kind {
            let pat = gen_pattern(&mut g, k);
            if Pat::check(&pat).is_err() {
                // Outside the grammar (a `**` after a starred segment):
                // refused, which `sb_import_differential.rs` checks.
                continue;
            }
            let paths = gen_paths(&mut g, k);
            let (cfg, a) = k.conn(&format!("[{}]", js(&pat)));
            let p = run(&cfg, &a);
            let Some(e) = Eval::new(&p, k.host()) else {
                // Refused: nothing of the connection is indexed. The
                // pattern passed the grammar, so a grammar refusal here is
                // a wrong refusal.
                if p.items
                    .iter()
                    .any(|i| i.text.contains("does not translate"))
                {
                    sound.push(format!("{k:?} {pat:?} refused by the grammar"));
                }
                continue;
            };
            let item = excl_item(&p, k.label(), &k.ptr(k.key(), 0));
            let exact = item.is_some_and(|i| i.text.contains("translated exactly:"));
            seen.exact += usize::from(exact);
            for path in &paths {
                let excluded = e.excluded(path);
                let source = source_excludes(k, &pat, path);
                seen.over += usize::from(excluded && !source);
                seen.exact_hits += usize::from(exact && excluded);
                seen.wide += usize::from(source);
                if exact && excluded != source {
                    sound.push(format!("{k:?} {pat:?} EXACT but differs on {path:?}"));
                }
                // Named: the exclusion's own item, or the connection's
                // letter-case item, is a possible (or definite) false
                // negative, listed under the report's false-negative
                // headings.
                let by = naming(&p, k.label(), &k.ptr(k.key(), 0));
                if excluded && !source {
                    match by {
                        None => sound.push(format!("{k:?} {pat:?} excludes {path:?} unnamed")),
                        // The "could affect" list never under-names: it
                        // names the selection item that holds the path.
                        Some(it) => {
                            let owner = path.split('/').next().unwrap_or_default();
                            let item = format!("{}:{owner}/", k.host());
                            if !it.text.contains(&item) && !it.text.contains("every selection item")
                            {
                                sound.push(format!(
                                    "{k:?} {pat:?} excludes {path:?}; {item} not named as affected"
                                ));
                            }
                        }
                    }
                }
                if source && !excluded {
                    rule2.push(format!(
                        "{k:?} {pat:?} matches {path:?}, which stops at {}",
                        e.stops_at(path)
                    ));
                }
            }
        }
    }
    (sound, rule2, seen)
}

/// What the properties exercised: EXACT patterns, paths an EXACT pattern
/// excludes, over-exclusions (excluded, not excluded by the source), and
/// paths the source excludes.
#[derive(Debug, Default)]
struct Seen {
    exact: usize,
    exact_hits: usize,
    over: usize,
    wide: usize,
}

#[test]
fn property_every_over_exclusion_is_named() {
    let (sound, _, seen) = properties(0x5eed_0001, 260);
    eprintln!("{seen:?}");
    assert!(
        sound.is_empty(),
        "{} unnamed over-exclusions, first: {:#?}",
        sound.len(),
        &sound[..sound.len().min(10)]
    );
    // Not vacuous: EXACT patterns were generated and excluded paths, and
    // there were over-exclusions to name.
    assert!(
        seen.exact >= 100 && seen.exact_hits >= 100 && seen.over >= 150,
        "{seen:?}"
    );
}

#[test]
fn property_never_widens() {
    let (_, rule2, seen) = properties(0x5eed_0002, 200);
    eprintln!("{seen:?}");
    assert!(
        rule2.is_empty(),
        "{} widened, first: {:#?}",
        rule2.len(),
        &rule2[..rule2.len().min(10)]
    );
    assert!(seen.wide >= 800, "{seen:?}");
}

/// The work bound at the input caps (`read::MAX_ARRAY` is 10,000 per
/// list): thousands of wildcard-first selections (each a possible target of
/// every exclusion) and thousands of INEXACT exclusions on one host. Every
/// exclusion gets its item, and the plan stays well inside the limit (the
/// per-exclusion work is capped, never a scan of the selection or of the
/// item list).
#[test]
fn work_scales_linearly_near_the_caps() {
    let n = 10_000;
    let sel: Vec<String> = (0..n).map(|i| js(&format!("g/p{i}"))).collect();
    let excl: Vec<String> = (0..n).map(|i| js(&format!("x{i}/a?"))).collect();
    let input = format!(
        r#"{{"connections": {{"review": {{"type": "gerrit", "url": "https://review.corp.test",
          "projects": [{}], "exclude": {{"projects": [{}]}}}}}}}}"#,
        sel.join(", "),
        excl.join(", ")
    );
    let mut a = Answers::default();
    let c = a.conn("gerrit", "review");
    c.accept_wider_listing = true;
    c.username = Some("lf".into());
    let t = Instant::now();
    // About 0.4 s in a debug build; the quadratic version took 8.5 s here.
    let p = plan_within(input, a, Duration::from_secs(4));
    eprintln!("plan() took {:?}", t.elapsed());
    for i in [0, n / 2, n - 1] {
        let it = excl_item(&p, "review", &K::Gerrit.ptr("projects", i)).unwrap();
        assert!(possible(it), "{it:#?}");
        // Version 1 refuses Gerrit project patterns, so the selection is
        // literal and no exclusion here can affect it; the time bound above
        // still covers n selections against n exclusions.
        assert!(
            it.text.contains("no selection item of host review"),
            "{}",
            it.text
        );
    }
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
