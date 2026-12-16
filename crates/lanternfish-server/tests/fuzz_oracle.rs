//! Seeded end-to-end oracle property for `search_code` (zero false
//! negatives, zero leaks) over generated corpora and generated queries.
//!
//! Each case builds a small corpus of real git repos from a seed (several
//! repos and branches, the same blob at several paths and refs, case
//! variants, non-ASCII text, CRLF, a long line, a repo only some principals
//! can see), indexes it once, and runs generated queries through the whole
//! request path (`search_code`: parser, admission, planner, index,
//! verification, ACL, rendering):
//!
//! - **D8 strings** (`syntax: "zoekt"`): a random boolean tree of content
//!   atoms (bare, `content:`, `regex:`, quoted or not, literal or regex),
//!   `repo:`/`file:`/`lang:` filter groups (OR of one kind, negated or not)
//!   spliced in at random top-level positions, and a case mode (`case:`
//!   term, request `case_sensitive`, or `case:auto`).
//! - **Structured patterns** (`syntax` absent): one atom, literal or regex.
//!
//! Truth is computed without the parser: each atom becomes a
//! `lanternfish_core::Query` from what the generator emitted (its own
//! `case:auto` rule), `RgOracle` answers it over the full manifest, and the
//! generator's tree, filter groups (independent regexes and an extension
//! table) and positivity rule combine the per-file answers. The expected
//! answer for a principal is that truth restricted to the refs the
//! principal may read; for `refs` absent, to default branches.
//!
//! Checked per query and principal: `matches` keys and line text equal the
//! truth exactly (missing = false negative, extra = wrong answer or leak),
//! `files` and `repo_counts` agree, `complete` is true, and the restricted
//! principal's whole response never names the hidden repo or carries a
//! token that only the hidden repo or the hidden ref contains.
//!
//! A query the generator considers valid must parse; an error fails the
//! test. At least a quarter of the queries must have a non-empty answer,
//! so the property cannot pass vacuously.
//!
//! `LANTERNFISH_FUZZ_CASES` (default 100000) / 1000 queries per corpus over
//! 4 corpora; `LANTERNFISH_FUZZ_SEED` as in the other `fuzz_*` tests.

#[path = "support/corpus.rs"]
mod corpus;
#[path = "support/fuzz.rs"]
mod fuzz;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use corpus::{Branch, RepoSpec, build_index, make_corpus};
use fuzz::{Rand, cases, seed};
use lanternfish_core::{Engine, Hit, Query, QueryClass, SearchOpts};
use lanternfish_oracle::RgOracle;
use lanternfish_server::admission::{Budgets, CancelToken};
use lanternfish_server::clock::{Clock, ManualClock};
use lanternfish_server::core::{Core, CoreConfig};
use lanternfish_server::principal::Principal;
use lanternfish_server::search_code::{SearchCodeArgs, search_code};
use lanternfish_server::snapshot::{IndexSnapshot, StaticSource};
use lanternfish_server::visibility::{AllVisible, RefSetVisibility};
use rand::{Rng, SeedableRng};
use regex::bytes::RegexBuilder;
use serde_json::{Value, json};

// ------------------------------------------------------------- corpus

const REPOS: &[(&str, &[&str])] = &[
    ("acme/app", &["main", "dev"]),
    ("acme/lib", &["main", "dev"]),
    ("secret/vault", &["main"]),
];

/// bob reads acme/* except acme/lib's dev branch.
const BOB: &[&str] = &["acme/*", "!acme/lib@refs/heads/dev"];

fn bob_sees(repo: &str, rf: &str) -> bool {
    repo.starts_with("acme/") && !(repo == "acme/lib" && rf == "refs/heads/dev")
}

/// Tokens only the hidden repo or the hidden ref ever contains.
const VAULT_TOKEN: &str = "VAULTONLY";
const HIDDEN_REF_TOKEN: &str = "LIBDEVONLY";

const PATHS: &[&str] = &[
    "src/main.rs",
    "src/lib.rs",
    "src/util.go",
    "lib/x.py",
    "docs/README.md",
    "docs/notes.txt",
    "a b/c.rs",
    "src/deep/nested/m.go",
    "x.y.rs",
    "\u{c9}cole/\u{e9}.py",
    "Makefile",
];

/// Content vocabulary: case variants, non-ASCII, regex metacharacters.
const VOC: &[&str] = &[
    "alpha",
    "Alpha",
    "ALPHA",
    "beta",
    "Beta",
    "gamma_1",
    "gamma_22",
    "delta",
    "bdelta",
    "\u{e9}p\u{e9}e",
    "\u{c9}P\u{c9}E",
    "na\u{ef}ve",
    "x.y",
    "xzy",
    "foo(bar)",
    "a+b",
    "err",
    "nil",
    "Kelvin",
    "kelvin",
    "\u{212a}elvin",
    "tab\there",
];

const SEPS: &[&str] = &[" ", " ", " ", "", "_", ".", "(", ")", "\t", ", ", "::"];

fn line(rng: &mut Rand, extra: Option<&str>) -> String {
    let mut s = String::new();
    for k in 0..rng.random_range(0..6) {
        if k > 0 {
            s.push_str(SEPS[rng.random_range(0..SEPS.len())]);
        }
        s.push_str(VOC[rng.random_range(0..VOC.len())]);
    }
    if let Some(t) = extra
        && rng.random_range(0..3) == 0
    {
        s.push(' ');
        s.push_str(t);
    }
    s
}

fn file_body(rng: &mut Rand, extra: Option<&str>) -> String {
    let mut s = String::new();
    let n = rng.random_range(0..24);
    for k in 0..n {
        if rng.random_range(0..25) == 0 {
            // A long line (cut in responses at `line_bytes`).
            let mut l = String::new();
            while l.len() < 6000 {
                l.push_str(&line(rng, extra));
                l.push(' ');
            }
            s.push_str(&l);
        } else {
            s.push_str(&line(rng, extra));
        }
        let last = k + 1 == n;
        if !(last && rng.random_range(0..3) == 0) {
            s.push_str(if rng.random_range(0..8) == 0 {
                "\r\n"
            } else {
                "\n"
            });
        }
    }
    s
}

fn gen_specs(rng: &mut Rand) -> Vec<RepoSpec> {
    let mut bodies: Vec<String> = Vec::new();
    let mut specs = Vec::new();
    for (repo, branches) in REPOS {
        let mut bs: Vec<Branch> = Vec::new();
        for b in *branches {
            let extra = if *repo == "secret/vault" {
                Some(VAULT_TOKEN)
            } else if *repo == "acme/lib" && *b == "dev" {
                Some(HIDDEN_REF_TOKEN)
            } else {
                None
            };
            let mut files = Vec::new();
            let mut paths: Vec<&'static str> = PATHS.to_vec();
            let n = rng.random_range(3..8);
            for _ in 0..n {
                let p = paths.remove(rng.random_range(0..paths.len()));
                // Reuse a blob (same content at another path or ref) when
                // this repo/ref may carry it: hidden tokens stay where they
                // belong.
                let body = if extra.is_none() && !bodies.is_empty() && rng.random_range(0..3) == 0 {
                    bodies[rng.random_range(0..bodies.len())].clone()
                } else {
                    let b = file_body(rng, extra);
                    if extra.is_none() {
                        bodies.push(b.clone());
                    }
                    b
                };
                files.push((p, body));
            }
            bs.push((b, files));
        }
        specs.push((*repo, "main", bs));
    }
    specs
}

// ------------------------------------------------------------ queries

/// A content atom as emitted: the value, the field, whether it is quoted.
#[derive(Debug, Clone)]
struct Atom {
    value: String,
    field: &'static str, // "", "c:", "content:", "regex:"
}

#[derive(Debug, Clone)]
enum E {
    A(usize),
    Not(Box<E>),
    And(Vec<E>),
    Or(Vec<E>),
}

/// Valid both as a literal and as a regex (none matches the empty string).
const WORDS: &[&str] = &[
    "alpha",
    "Alpha",
    "ALPHA",
    "beta",
    "gamma_1",
    "delta",
    "x.y",
    "foo(bar)",
    "a+b",
    "err",
    "nil",
    "Kelvin",
    "kelvin",
    "\u{e9}p\u{e9}e",
    "\u{c9}P\u{c9}E",
    "na\u{ef}ve",
    "tab",
    "VAULTONLY",
    "LIBDEVONLY",
    "elvin",
];

/// Regex-only values.
const REGEXES: &[&str] = &[
    "alp?ha",
    "gam+a_\\d+",
    "[bd]el?ta",
    "^beta",
    "ta$",
    "\u{e9}+",
    "a\\+b",
    "x\\.y",
    "(err|nil)",
    "K.lvin",
    "\\bnil\\b",
    "[[:upper:]]{2,}",
    "tab\\there",
    "\\(bar\\)",
    "alpha.*beta",
    "[^a-z ]lpha",
    "\\x{e9}",
];

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Repo,
    File,
    Lang,
}

const REPO_VALUES: &[&str] = &["^acme/", "vault", "app$", "ACME", "acme/(app|lib)", "l.b"];
const FILE_VALUES: &[&str] = &[
    "\\.rs$",
    "^src/",
    "docs",
    "\\.(go|py)$",
    "\u{e9}",
    "^a b/",
    "README",
    "readme",
    "nested/",
];
/// `(lang: value, extensions)`: an independent table for the corpus's
/// extensions.
const LANGS: &[(&str, &[&str])] = &[
    ("rust", &["rs"]),
    ("go", &["go"]),
    ("python", &["py"]),
    ("py", &["py"]),
    ("markdown", &["md"]),
    ("text", &["txt"]),
];

#[derive(Debug, Clone)]
struct Group {
    kind: Kind,
    negated: bool,
    alts: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Case {
    Yes,
    No,
    Auto,
}

#[derive(Debug, Clone)]
struct Gen {
    atoms: Vec<Atom>,
    tree: E,
    groups: Vec<Group>,
    /// The request's `regex` (default true for D8).
    regex: bool,
    case: Case,
    /// How the case mode is given: a `case:` term, the request field, or
    /// nothing (auto).
    case_term: bool,
    query: String,
}

fn needs_quotes(v: &str) -> bool {
    v.chars()
        .any(|c| c.is_whitespace() || matches!(c, '(' | ')' | '"'))
        || v.starts_with('-')
}

fn quote(v: &str) -> String {
    let mut s = String::from("\"");
    for c in v.chars() {
        if c == '\\' || c == '"' {
            s.push('\\');
        }
        s.push(c);
    }
    s.push('"');
    s
}

fn render_value(rng: &mut Rand, v: &str) -> String {
    if needs_quotes(v) || rng.random_range(0..4) == 0 {
        quote(v)
    } else {
        v.to_string()
    }
}

fn new_atom(rng: &mut Rand, atoms: &mut Vec<Atom>, regex_default: bool) -> usize {
    let field = ["", "", "", "c:", "content:", "regex:"][rng.random_range(0..6)];
    let is_regex = field == "regex:" || regex_default;
    let value = if is_regex && rng.random_range(0..2) == 0 {
        REGEXES[rng.random_range(0..REGEXES.len())]
    } else {
        WORDS[rng.random_range(0..WORDS.len())]
    };
    atoms.push(Atom {
        value: value.to_string(),
        field,
    });
    atoms.len() - 1
}

fn gen_tree(
    rng: &mut Rand,
    atoms: &mut Vec<Atom>,
    regex_default: bool,
    depth: usize,
    budget: &mut usize,
) -> E {
    *budget = budget.saturating_sub(1);
    if depth >= 3 || *budget == 0 || rng.random_range(0..3) == 0 {
        let a = E::A(new_atom(rng, atoms, regex_default));
        return if rng.random_range(0..4) == 0 {
            E::Not(Box::new(a))
        } else {
            a
        };
    }
    let mut sub = |rng: &mut Rand, atoms: &mut Vec<Atom>| {
        (0..rng.random_range(2..4))
            .map(|_| gen_tree(rng, atoms, regex_default, depth + 1, budget))
            .collect::<Vec<_>>()
    };
    match rng.random_range(0..4) {
        0 => {
            // No double negation: negate a group.
            let xs = sub(rng, atoms);
            E::Not(Box::new(E::Or(xs)))
        }
        1 | 2 => E::And(sub(rng, atoms)),
        _ => E::Or(sub(rng, atoms)),
    }
}

fn render_tree(rng: &mut Rand, e: &E, atoms: &[Atom], ctx: u8) -> String {
    match e {
        E::A(i) => {
            let a = &atoms[*i];
            format!("{}{}", a.field, render_value(rng, &a.value))
        }
        E::Not(x) => {
            let inner = render_tree(rng, x, atoms, 2);
            if matches!(**x, E::A(_)) {
                format!("-{inner}")
            } else {
                format!("-({inner})")
            }
        }
        E::And(xs) => {
            let s = xs
                .iter()
                .map(|x| render_tree(rng, x, atoms, 1))
                .collect::<Vec<_>>()
                .join(" ");
            if ctx >= 1 { format!("({s})") } else { s }
        }
        E::Or(xs) => {
            let s = xs
                .iter()
                .map(|x| render_tree(rng, x, atoms, 0))
                .collect::<Vec<_>>()
                .join(" or ");
            if ctx >= 1 { format!("({s})") } else { s }
        }
    }
}

fn render_group(rng: &mut Rand, g: &Group) -> String {
    let name = match g.kind {
        Kind::Repo => ["repo:", "r:"][rng.random_range(0..2)],
        Kind::File => ["file:", "f:"][rng.random_range(0..2)],
        Kind::Lang => ["lang:", "l:"][rng.random_range(0..2)],
    };
    let terms: Vec<String> = g
        .alts
        .iter()
        .map(|v| format!("{name}{}", render_value(rng, v)))
        .collect();
    let body = if terms.len() == 1 {
        terms[0].clone()
    } else {
        format!("({})", terms.join(" or "))
    };
    if g.negated { format!("-{body}") } else { body }
}

fn gen_query(rng: &mut Rand) -> Gen {
    let regex = rng.random_range(0..4) != 0;
    let mut atoms = Vec::new();
    // Every OR branch has a positive atom first (the parser refuses a
    // branch without one).
    let branch = |rng: &mut Rand, atoms: &mut Vec<Atom>| {
        let first = E::A(new_atom(rng, atoms, regex));
        // Half the branches are one atom, the rest small trees: long
        // conjunctions are almost always empty, which would leave case
        // folding and filters untested.
        if rng.random_range(0..2) == 0 {
            return first;
        }
        let mut budget = 3;
        E::And(vec![first, gen_tree(rng, atoms, regex, 1, &mut budget)])
    };
    let tree = if rng.random_range(0..3) == 0 {
        E::Or(vec![branch(rng, &mut atoms), branch(rng, &mut atoms)])
    } else {
        branch(rng, &mut atoms)
    };
    let mut groups = Vec::new();
    for _ in 0..rng.random_range(0..3) {
        let kind = [Kind::Repo, Kind::File, Kind::Lang][rng.random_range(0..3)];
        let pool: Vec<&str> = match kind {
            Kind::Repo => REPO_VALUES.to_vec(),
            Kind::File => FILE_VALUES.to_vec(),
            Kind::Lang => LANGS.iter().map(|(n, _)| *n).collect(),
        };
        let alts = (0..rng.random_range(1..3))
            .map(|_| pool[rng.random_range(0..pool.len())].to_string())
            .collect();
        groups.push(Group {
            kind,
            negated: rng.random_range(0..4) == 0,
            alts,
        });
    }
    let case = [Case::Yes, Case::No, Case::Auto][rng.random_range(0..3)];
    let case_term = rng.random_range(0..2) == 0;
    // Top-level conjuncts: the content (spliced when it is an AND), the
    // groups and the case term, shuffled.
    let mut parts: Vec<String> = match &tree {
        E::And(xs) => xs.iter().map(|x| render_tree(rng, x, &atoms, 1)).collect(),
        E::Or(_) if !groups.is_empty() || case_term => {
            vec![format!("({})", render_tree(rng, &tree, &atoms, 0))]
        }
        x => vec![render_tree(rng, x, &atoms, 0)],
    };
    for g in &groups {
        parts.push(render_group(rng, g));
    }
    if case_term {
        parts.push(
            match case {
                Case::Yes => "case:yes",
                Case::No => "case:no",
                Case::Auto => "case:auto",
            }
            .to_string(),
        );
    }
    for i in (1..parts.len()).rev() {
        let j = rng.random_range(0..=i);
        parts.swap(i, j);
    }
    Gen {
        query: parts.join(" "),
        atoms,
        tree,
        groups,
        regex,
        case,
        case_term,
    }
}

/// `case:auto`, written here from the documented rule: sensitive iff an
/// uppercase character appears outside a regex escape.
fn auto_sensitive(v: &str, regex: bool) -> bool {
    let cs: Vec<char> = v.chars().collect();
    let mut i = 0;
    while i < cs.len() {
        if regex && cs[i] == '\\' {
            i += 2;
            continue;
        }
        if cs[i].is_uppercase() {
            return true;
        }
        i += 1;
    }
    false
}

fn sensitive(g: &Gen, v: &str, regex: bool) -> bool {
    match g.case {
        Case::Yes => true,
        Case::No => false,
        Case::Auto => auto_sensitive(v, regex),
    }
}

fn atom_query(g: &Gen, a: &Atom) -> Query {
    let is_regex = a.field == "regex:" || g.regex;
    Query {
        id: "atom".into(),
        class: QueryClass::C1,
        pattern: a.value.clone(),
        is_regex,
        case_sensitive: sensitive(g, &a.value, is_regex),
        filters: Default::default(),
        k: None,
    }
}

fn eval(e: &E, t: &[bool]) -> bool {
    match e {
        E::A(i) => t[*i],
        E::Not(x) => !eval(x, t),
        E::And(xs) => xs.iter().all(|x| eval(x, t)),
        E::Or(xs) => xs.iter().any(|x| eval(x, t)),
    }
}

fn positives(e: &E, pos: bool, out: &mut Vec<bool>) {
    match e {
        E::A(i) => out[*i] = pos,
        E::Not(x) => positives(x, false, out),
        E::And(xs) | E::Or(xs) => xs.iter().for_each(|x| positives(x, pos, out)),
    }
}

fn group_passes(g: &Gen, gr: &Group, repo: &str, path: &str) -> bool {
    let any = gr.alts.iter().any(|v| match gr.kind {
        Kind::Lang => {
            let exts = LANGS.iter().find(|(n, _)| n == v).unwrap().1;
            let file = path.rsplit('/').next().unwrap();
            file.rsplit_once('.')
                .is_some_and(|(stem, ext)| !stem.is_empty() && exts.contains(&ext))
        }
        Kind::Repo | Kind::File => {
            let rx = RegexBuilder::new(v)
                .unicode(false)
                .case_insensitive(!sensitive(g, v, true))
                .build()
                .unwrap();
            rx.is_match(if gr.kind == Kind::Repo { repo } else { path }.as_bytes())
        }
    });
    any != gr.negated
}

// -------------------------------------------------------------- truth

type Key = (String, String, String, u64);
type GroupKey = (String, String, String);

fn shown(text: &str) -> String {
    let max = Budgets::default().line_bytes;
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

struct Truths<'a> {
    rg: &'a RgOracle,
    cache: HashMap<(String, bool, bool), Arc<BTreeMap<Key, String>>>,
}

impl Truths<'_> {
    fn of(&mut self, q: &Query) -> Arc<BTreeMap<Key, String>> {
        let key = (q.pattern.clone(), q.is_regex, q.case_sensitive);
        if let Some(t) = self.cache.get(&key) {
            return t.clone();
        }
        let hits: Vec<Hit> = self.rg.search(q, &SearchOpts::exhaustive()).unwrap().hits;
        let t: BTreeMap<Key, String> = hits
            .into_iter()
            .map(|h| {
                (
                    (h.repo, h.ref_name, h.path, h.line_number),
                    shown(h.line_text.as_deref().unwrap_or("")),
                )
            })
            .collect();
        let t = Arc::new(t);
        self.cache.insert(key, t.clone());
        t
    }
}

fn want_of(g: &Gen, truths: &mut Truths<'_>) -> BTreeMap<Key, String> {
    let per_atom: Vec<Arc<BTreeMap<Key, String>>> = g
        .atoms
        .iter()
        .map(|a| truths.of(&atom_query(g, a)))
        .collect();
    let files: Vec<BTreeSet<GroupKey>> = per_atom
        .iter()
        .map(|t| {
            t.keys()
                .map(|(r, f, p, _)| (r.clone(), f.clone(), p.clone()))
                .collect()
        })
        .collect();
    let mut pos = vec![false; g.atoms.len()];
    positives(&g.tree, true, &mut pos);
    let mut want = BTreeMap::new();
    // A matching file has a positive atom, so the union of atom files
    // covers every candidate.
    for gk in files.iter().flatten().collect::<BTreeSet<_>>() {
        let t: Vec<bool> = files.iter().map(|s| s.contains(gk)).collect();
        if !eval(&g.tree, &t) || !g.groups.iter().all(|gr| group_passes(g, gr, &gk.0, &gk.2)) {
            continue;
        }
        for (i, truth) in per_atom.iter().enumerate() {
            if !pos[i] {
                continue;
            }
            for (k, v) in truth.range(
                (gk.0.clone(), gk.1.clone(), gk.2.clone(), 0)
                    ..=(gk.0.clone(), gk.1.clone(), gk.2.clone(), u64::MAX),
            ) {
                want.insert(k.clone(), v.clone());
            }
        }
    }
    want
}

// ------------------------------------------------------------ calling

fn call(core: &Core, who: &str, args: &Value) -> Value {
    let a: SearchCodeArgs = serde_json::from_value(args.clone()).expect("args");
    match search_code(core, &Principal::user(who), &a, CancelToken::new()) {
        Ok(r) => serde_json::to_value(r).unwrap(),
        Err(e) => e.to_json(),
    }
}

fn match_keys(v: &Value) -> BTreeMap<Key, String> {
    let mut out = BTreeMap::new();
    for row in v["results"].as_array().unwrap_or_else(|| panic!("{v}")) {
        for l in row["lines"].as_array().unwrap() {
            out.insert(
                (
                    row["repo"].as_str().unwrap().to_string(),
                    row["ref"].as_str().unwrap().to_string(),
                    row["path"].as_str().unwrap().to_string(),
                    l[0].as_u64().unwrap(),
                ),
                l[1].as_str().unwrap().to_string(),
            );
        }
    }
    out
}

fn file_counts(want: &BTreeMap<Key, String>) -> BTreeMap<GroupKey, u64> {
    let mut m = BTreeMap::new();
    for (r, f, p, _) in want.keys() {
        *m.entry((r.clone(), f.clone(), p.clone())).or_insert(0) += 1;
    }
    m
}

fn files_of(v: &Value) -> BTreeMap<GroupKey, u64> {
    v["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| {
            (
                (
                    r["repo"].as_str().unwrap().to_string(),
                    r["ref"].as_str().unwrap().to_string(),
                    r["path"].as_str().unwrap().to_string(),
                ),
                r["match_count"].as_u64().unwrap(),
            )
        })
        .collect()
}

fn ref_counts(want: &BTreeMap<Key, String>) -> BTreeMap<(String, String), (u64, u64)> {
    let mut m: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();
    for ((r, f, _), n) in file_counts(want) {
        let e = m.entry((r, f)).or_default();
        e.0 += n;
        e.1 += 1;
    }
    m
}

fn counts_of(v: &Value) -> BTreeMap<(String, String), (u64, u64)> {
    v["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .iter()
        .map(|r| {
            assert_eq!(r["exact"], true, "{r}");
            (
                (
                    r["repo"].as_str().unwrap().to_string(),
                    r["ref"].as_str().unwrap().to_string(),
                ),
                (
                    r["match_count"].as_u64().unwrap(),
                    r["file_count"].as_u64().unwrap(),
                ),
            )
        })
        .collect()
}

// --------------------------------------------------------------- test

fn core_with(snap: &Arc<dyn IndexSnapshot>, bob: bool) -> Core {
    let clock = Arc::new(ManualClock::fixed());
    let vis: Arc<dyn lanternfish_server::visibility::Visibility> = if bob {
        Arc::new(RefSetVisibility::from_rules([("bob", BOB)], clock.now()).unwrap())
    } else {
        Arc::new(AllVisible::new(clock.now()))
    };
    Core::with_config(
        Arc::new(StaticSource::new(snap.clone())),
        vis,
        clock,
        CoreConfig::default(),
    )
}

#[test]
fn generated_queries_equal_the_oracle_for_every_principal() {
    let corpora = 4;
    let per = (cases() / 1000).max(5);
    let (mut checked, mut nonempty, mut bob_nonempty) = (0usize, 0usize, 0usize);
    for c in 0..corpora {
        let cseed = seed() ^ (c as u64 + 1).wrapping_mul(0xa076_1d64_78bd_642f);
        let mut rng = Rand::seed_from_u64(cseed);
        let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let m = make_corpus(&dir.path().join("git"), "fuzz", gen_specs(&mut rng));
        let snap = build_index(&m, &dir.path().join("idx"));
        let rg_dir = dir.path().join("rg");
        std::fs::create_dir_all(&rg_dir).unwrap();
        let mut rg = RgOracle::legacy_d2();
        rg.index(&m, &rg_dir).unwrap();
        let mut truths = Truths {
            rg: &rg,
            cache: HashMap::new(),
        };
        let alice = core_with(&snap, false);
        let bob = core_with(&snap, true);
        let defaults: HashMap<&str, &str> = m
            .repos
            .iter()
            .map(|r| (r.repo_id.as_str(), r.default_branch.as_str()))
            .collect();
        for i in 0..per {
            let ctx = format!("seed={} corpus={c} case={i}", seed());
            let structured = rng.random_range(0..4) == 0;
            let (args, want) = if structured {
                let regex = rng.random_range(0..2) == 0;
                let pool = if regex { REGEXES } else { WORDS };
                let v = pool[rng.random_range(0..pool.len())];
                let cs = rng.random_range(0..2) == 0;
                let q = Query {
                    id: "s".into(),
                    class: QueryClass::C1,
                    pattern: v.into(),
                    is_regex: regex,
                    case_sensitive: cs,
                    filters: Default::default(),
                    k: None,
                };
                (
                    json!({"query": v, "regex": regex, "case_sensitive": cs}),
                    (*truths.of(&q)).clone(),
                )
            } else {
                let g = gen_query(&mut rng);
                let mut a = json!({"query": g.query, "syntax": "zoekt"});
                if !g.regex {
                    a["regex"] = json!(false);
                }
                if !g.case_term && g.case != Case::Auto {
                    a["case_sensitive"] = json!(g.case == Case::Yes);
                }
                let w = want_of(&g, &mut truths);
                (a, w)
            };
            let all_refs = rng.random_range(0..4) != 0;
            let mut args = args;
            args["k"] = Value::Null;
            if all_refs {
                args["refs"] = json!(["refs/**"]);
            }
            let want: BTreeMap<Key, String> = want
                .into_iter()
                .filter(|((r, f, _, _), _)| {
                    all_refs || defaults.get(r.as_str()) == Some(&f.as_str())
                })
                .collect();
            let bob_want: BTreeMap<Key, String> = want
                .iter()
                .filter(|((r, f, _, _), _)| bob_sees(r, f))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            checked += 1;
            nonempty += usize::from(!want.is_empty());
            bob_nonempty += usize::from(!bob_want.is_empty());
            for (who, core, w) in [("alice", &alice, &want), ("bob", &bob, &bob_want)] {
                let got = call(core, who, &args);
                assert!(
                    got.get("error").is_none(),
                    "{ctx}: {who}: generated query refused: {args} -> {got}"
                );
                assert_eq!(got["complete"], true, "{ctx}: {who}: {args} -> {got}");
                let keys = match_keys(&got);
                if &keys != w {
                    let missing: Vec<_> = w.keys().filter(|k| !keys.contains_key(*k)).collect();
                    let extra: Vec<_> = keys.keys().filter(|k| !w.contains_key(*k)).collect();
                    panic!(
                        "{ctx}: {who}: {args}\nmissing (false negatives): {missing:?}\n\
                         extra: {extra:?}\ntext differs: {}",
                        keys.iter().any(|(k, v)| w.get(k).is_some_and(|x| x != v))
                    );
                }
                if who == "bob" {
                    let s = got.to_string();
                    for t in ["secret/vault", VAULT_TOKEN, HIDDEN_REF_TOKEN] {
                        assert!(!s.contains(t), "{ctx}: bob sees {t}: {args} -> {s}");
                    }
                }
                let mut f = args.clone();
                f["mode"] = json!("files");
                assert_eq!(
                    files_of(&call(core, who, &f)),
                    file_counts(w),
                    "{ctx}: {who} files {args}"
                );
                let mut r = args.clone();
                r["mode"] = json!("repo_counts");
                r.as_object_mut().unwrap().remove("k");
                assert_eq!(
                    counts_of(&call(core, who, &r)),
                    ref_counts(w),
                    "{ctx}: {who} repo_counts {args}"
                );
            }
        }
    }
    eprintln!(
        "fuzz_oracle: {checked} queries x 2 principals x 3 modes; {nonempty} non-empty for alice, \
         {bob_nonempty} for bob"
    );
    assert!(nonempty * 4 >= checked, "vacuous: {nonempty}/{checked}");
    assert!(
        bob_nonempty * 8 >= checked,
        "vacuous for bob: {bob_nonempty}/{checked}"
    );
}
