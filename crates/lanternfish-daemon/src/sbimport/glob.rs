//! Source glob → lanternfish policy glob (design `sb-import.md` §5.1.5).
//!
//! The source's dialect is the one measured for Sourcebot v5.1.16
//! (micromatch 4.0.8 `isMatch` with no options; the rows are
//! `tests/fixtures/sourcebot/verified-dialect.tsv`). Later versions are
//! closed source and unverifiable. Two translations:
//! - [`ref_glob`] (branches, tags): the source matches short ref names in
//!   the policy's own dialect, so the translation is literal; `?` and
//!   classes are dropped and named.
//! - [`exclusion`] (exclusion lists): the result matches **at least**
//!   every lanternfish path whose source string (the measured string per
//!   host kind, [`Target`]) the pattern matches; `?` and classes become
//!   `*`. A pattern that can never match that string yields nothing.
//!
//! Every glob returned has passed `Glob::parse`. Globs carry no `host:`
//! prefix; the policy builder adds it.

use std::collections::BTreeSet;
use std::ops::Deref;

use lanternfish_scm::policy::{
    BudgetSpec, DefaultSpec, Glob, MatchSpec, PolicyDoc, PolicySpec, RefsSpec,
};

/// Globs per source pattern in the "at least" direction **[T]**.
pub const MAX_VARIANTS: usize = 64;
/// Bytes per source pattern (`Glob`'s own limit).
const MAX_PATTERN: usize = 512;
/// `*` runs per pattern, a `**` segment counting as one. The
/// source's matcher backtracks exponentially on many stars (measured: `a*`
/// forty times then `b`, against eighty `a`s, did not finish in 10 s).
const MAX_STARS: usize = 4;

// ---- the choke point --------------------------------------------------------
//
// Every source pattern the importer translates (exclusions, selections,
// override repos, branches, tags) becomes a [`Pat`] first, and only
// [`Pat::check`] makes one. Every string that reaches a generated policy is
// a [`PGlob`], made only in this module: by a translation of a `Pat`, or
// from a literal name that passed [`literal_seg`]. Policy structs are built
// only by [`policy_spec`] and [`policy_doc`]. `tests/sb_import_exact.rs`
// fails if another module of `sbimport` builds a `Pat`, a `PGlob` or a
// policy struct itself.

/// A source pattern that passed the grammar (design §5.1.5, "Grammar").
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pat(String);

impl Pat {
    /// The grammar check: `Err` names the construct (fixed text, never the
    /// pattern).
    pub fn check(s: &str) -> Result<Pat, &'static str> {
        grammar(s)?;
        Ok(Pat(s.to_string()))
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The refusal of a brace group (fixed text).
pub const BRACES: &str = "a { } brace group or a comma (write the alternatives as separate \
     patterns)";
/// The refusal of `<segment with *>/**` (fixed text).
pub const STAR_THEN_GLOBSTAR: &str = "a ** segment right after a segment that holds a * (the \
     source then needs at least one more segment, which a policy cannot say)";

/// A name character of the grammar: ASCII letters, digits, `.`, `_`, `-`.
fn name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

/// The pattern grammar, an allowlist (design §5.1.5):
///
/// ```text
/// pattern  = segment *("/" segment)          1..512 bytes, ASCII only
/// segment  = "**" | 1*(name | "*" | "?" | class)
///            (not "." or "..", no "**" inside a segment, and no "**"
///            right after a segment holding a "*")
/// name     = ALPHA / DIGIT / "." / "_" / "-"
/// class    = "[" 1*(name-not-dash | range) "]"
/// range    = DIGIT "-" DIGIT | lower "-" lower | upper "-" upper  (in order)
/// ```
///
/// Everything else is refused before translation: every non-ASCII
/// character (so every control, format (Cf), line or paragraph separator,
/// non-ASCII space and non-ASCII letter), braces and commas (write the
/// alternatives as separate patterns), `(`, `)`, `|`, `!`, `+`, `@`, `\`,
/// spaces and other ASCII punctuation, negated or empty classes, a leading
/// `./` or `/`, a trailing `/`, empty, `.` and `..` segments, a `**`
/// segment right after a segment that holds a `*` (the source then needs
/// one more segment: `v*/**` does not match `v1`), and more than four `*`
/// or `**` wildcards. Each refusal and its measured reason is listed in
/// design §5.1.5 ("Refused constructs") and checked by
/// `tests/sb_import_exact.rs`; the accepted grammar is checked against the
/// source's matcher by `tests/sb_import_differential.rs`.
fn grammar(s: &str) -> Result<(), &'static str> {
    if s.is_empty() {
        return Err("an empty pattern");
    }
    if s.len() > MAX_PATTERN {
        return Err("a pattern longer than 512 bytes");
    }
    for c in s.chars() {
        if !c.is_ascii() {
            return Err(
                "a character outside ASCII (every control, format, separator, \
                        non-ASCII space and non-ASCII letter is refused)",
            );
        }
        let b = c as u8;
        if name_byte(b) || matches!(b, b'/' | b'*' | b'?' | b'[' | b']') {
            continue;
        }
        return Err(match b {
            b'{' | b'}' | b',' => BRACES,
            b'(' | b')' => "parentheses",
            b'|' => "a | alternative",
            b'!' => "a ! (negation)",
            b'\\' => "a backslash",
            b'+' | b'@' => "a + or @ (extended glob syntax)",
            b' ' => "a space",
            _ if b.is_ascii_control() => "a control character",
            _ => "an ASCII character outside letters, digits, . _ - and the glob syntax",
        });
    }
    if s.starts_with("./") {
        return Err("a leading ./");
    }
    if s.starts_with('/') {
        return Err("a leading /");
    }
    if s.ends_with('/') {
        return Err("a trailing /");
    }
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'[' => {
                let start = i + 1;
                match b.get(start) {
                    Some(b'!' | b'^') => return Err("a negated [ ] class"),
                    Some(b']') => return Err("an empty [ ] class"),
                    _ => {}
                }
                let mut j = start;
                while j < b.len() && b[j] != b']' {
                    if !name_byte(b[j]) {
                        return Err(
                            "a character inside a [ ] class other than letters, digits, \
                                    . _ and ranges",
                        );
                    }
                    j += 1;
                }
                if j == b.len() {
                    return Err("an unterminated [ ] class");
                }
                class_items(&b[start..j])?;
                i = j;
            }
            b']' => return Err("an unbalanced ]"),
            _ => {}
        }
        i += 1;
    }
    let segs: Vec<&str> = s.split('/').collect();
    for (k, seg) in segs.iter().enumerate() {
        if seg.is_empty() {
            return Err("an empty path segment");
        }
        if *seg == "." || *seg == ".." {
            return Err("a . or .. segment");
        }
        if *seg != "**" && seg.contains("**") {
            return Err("** inside a segment");
        }
        if *seg == "**" && k > 0 && segs[k - 1] != "**" && segs[k - 1].contains('*') {
            return Err(STAR_THEN_GLOBSTAR);
        }
    }
    let stars: usize = segs
        .iter()
        .map(|seg| {
            if *seg == "**" {
                1
            } else {
                seg.split(|c| c != '*').filter(|r| !r.is_empty()).count()
            }
        })
        .sum();
    if stars > MAX_STARS {
        return Err(
            "more than four * or ** wildcards (the source's matcher can take exponential \
                    time on many)",
        );
    }
    Ok(())
}

/// The items of a class: name bytes other than `-`, and in-order ranges
/// within digits, lowercase or uppercase letters.
fn class_items(inner: &[u8]) -> Result<(), &'static str> {
    let kind = |c: u8| {
        if c.is_ascii_digit() {
            1
        } else if c.is_ascii_lowercase() {
            2
        } else if c.is_ascii_uppercase() {
            3
        } else {
            0
        }
    };
    let mut k = 0;
    while k < inner.len() {
        if inner[k] == b'-' {
            return Err("a - in a [ ] class that is not a range");
        }
        if inner.get(k + 1) == Some(&b'-') {
            let (Some(&lo), Some(&hi)) = (inner.get(k), inner.get(k + 2)) else {
                return Err("a - in a [ ] class that is not a range");
            };
            if kind(lo) == 0 || kind(lo) != kind(hi) || lo > hi {
                return Err(
                    "a [ ] range that is not in order within digits, lowercase or \
                            uppercase letters",
                );
            }
            k += 3;
        } else {
            k += 1;
        }
    }
    Ok(())
}

/// A string bound for a generated policy file: a translated pattern, a
/// literal name, or one of the fixed forms. Only this module makes one.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PGlob(String);

impl std::fmt::Display for PGlob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Deref for PGlob {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

/// What follows a literal name in a selection glob.
#[derive(Debug, Clone, Copy)]
pub enum Under {
    /// `name/*`: one segment below (an organisation's repositories).
    One,
    /// `name/**`: any depth below (a group with subgroups).
    Any,
}

/// A non-ASCII letter or number of the generated table
/// ([`super::letters_table`], general categories L and N): every combining
/// mark (category M) is out, and so is any character the table's Unicode
/// version does not assign, whatever the standard library's version says
/// (fail closed). Review 5: marks stack invisibly on a letter, so a name
/// that carries one is not the name an operator reads.
pub(crate) fn letter_or_number(c: char) -> bool {
    let c = c as u32;
    let t = super::letters_table::LN;
    let i = t.partition_point(|&(_, hi)| hi < c);
    i < t.len() && t[i].0 <= c
}

/// One segment of a literal name (a selection item, never a pattern): not
/// empty, `.` or `..`; ASCII graphic characters and the ASCII space, but
/// none the source's matcher may read as syntax
/// (`* ? [ ] { } \ / ! ( ) | + @ ,`); or non-ASCII letters and numbers
/// ([`letter_or_number`]: no control, format, separator, invisible
/// character or combining mark). Combining marks are refused on every host
/// (round 6), the vowel signs and viramas of Indic and Thai scripts
/// included. No host needs them here today: every kind's own name check
/// (and, for Azure DevOps, the schema's ASCII `\w` patterns) refuses
/// non-ASCII before this runs, so this is the last line, not the first. A
/// name outside this is a named false negative, never a literal the source
/// may have globbed.
pub fn literal_seg(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.chars().all(|c| {
            if c.is_ascii() {
                (c.is_ascii_graphic() || c == ' ')
                    && !matches!(
                        c,
                        '*' | '?'
                            | '['
                            | ']'
                            | '{'
                            | '}'
                            | '\\'
                            | '/'
                            | '!'
                            | '('
                            | ')'
                            | '|'
                            | '+'
                            | '@'
                            | ','
                    )
            } else {
                letter_or_number(c)
            }
        })
}

impl PGlob {
    fn new(s: String) -> Self {
        Self(s)
    }
    /// A literal path (`org/repo`, `group/sub/project`); `None` unless
    /// every segment passes [`literal_seg`] and it parses as a glob.
    pub fn name(path: &str) -> Option<Self> {
        (path.split('/').all(literal_seg) && parse_ok(path)).then(|| Self(path.to_string()))
    }
    /// The path of a plain-git repository URL (never a source pattern: the
    /// source does not glob it), as written in the URL (`https_url` does
    /// not decode or encode it): non-empty segments other than `.` and
    /// `..`, of ASCII graphic characters other than `* ? [ ] { } \\`.
    /// Non-ASCII is refused (design §5.1.5, "Literal selection names"): a
    /// URL path can always be written percent-encoded, which is ASCII, and
    /// the standard library has no Unicode category data to tell a
    /// combining mark from a letter (`U+0345` is Alphabetic).
    pub fn url_path(path: &str) -> Option<Self> {
        let ok = path
            .split('/')
            .all(|s| !s.is_empty() && s != "." && s != "..")
            && path.chars().all(|c| {
                c.is_ascii_graphic() && !matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '\\')
            })
            && parse_ok(path);
        ok.then(|| Self(path.to_string()))
    }
    /// A literal path with `/*` or `/**` after it.
    pub fn under(path: &str, w: Under) -> Option<Self> {
        let g = match w {
            Under::One => format!("{path}/*"),
            Under::Any => format!("{path}/**"),
        };
        (path.split('/').all(literal_seg) && parse_ok(&g)).then_some(Self(g))
    }
    /// `*/*/…` with `n` segments (a host selected whole, one path shape).
    pub fn stars(n: usize) -> Self {
        Self(vec!["*"; n.max(1)].join("/"))
    }
    /// `**`: every repository of the host.
    pub fn all() -> Self {
        Self("**".into())
    }
    /// `@default` (a `refs.include` entry).
    pub fn default_ref() -> Self {
        Self("@default".into())
    }
}

/// The policy flags of [`policy_spec`].
#[derive(Debug, Clone, Copy)]
pub struct Flags {
    pub forks: bool,
    pub archived: bool,
    pub ignore_case: bool,
    pub skip_repo: bool,
    /// `refs.max_refs` (the source's 64-revision cut, §5.1.4).
    pub max_refs: Option<usize>,
}

/// One generated policy: the only builder of a `PolicySpec` in the
/// importer. Repo globs get the `host:` prefix here.
pub fn policy_spec(
    name: String,
    host: &str,
    repos: &[PGlob],
    exclude_repos: &[PGlob],
    f: Flags,
    include: &[PGlob],
) -> PolicySpec {
    let pre =
        |v: &[PGlob]| -> Vec<String> { v.iter().map(|g| format!("{host}:{}", g.0)).collect() };
    PolicySpec {
        name,
        matcher: MatchSpec {
            repos: pre(repos),
            exclude_repos: pre(exclude_repos),
            forks: f.forks,
            archived: f.archived,
            // Set everywhere: a selected `~name` path must not fall through
            // to `sb-rest` unnamed (As built).
            personal: true,
            ignore_case: f.ignore_case,
        },
        refs: RefsSpec {
            include: include.iter().map(|g| g.0.clone()).collect(),
            max_refs: f.max_refs,
            ..RefsSpec::default()
        },
        budget: BudgetSpec::default(),
        skip_repo: f.skip_repo,
    }
}

/// A generated policy document with the `[default]` of `@default` only:
/// the only builder of a `PolicyDoc` in the importer.
pub fn policy_doc(policy: Vec<PolicySpec>) -> PolicyDoc {
    PolicyDoc {
        policy,
        default: Some(DefaultSpec {
            refs: RefsSpec {
                include: vec![PGlob::default_ref().0],
                ..RefsSpec::default()
            },
            budget: BudgetSpec::default(),
        }),
    }
}

fn parse_ok(g: &str) -> bool {
    Glob::parse(g).is_ok()
}

/// The translation of branch and tag patterns ([`ref_glob`]; design
/// §5.1.5, "Ref patterns"). The source matches them against the short ref
/// name (measured, v5.1.16): `*` within one segment, `**` a whole segment
/// for zero or more segments, letter case kept, the policy's dialect
/// exactly. Every character is kept. Refused: `?` and `[…]` (no policy equivalent; dropped and named).
/// The dot rule cannot matter: git refuses ref components starting with
/// `.`.
fn ref_less(p: &Pat) -> Result<Vec<String>, &'static str> {
    if p.as_str().contains(['?', '[', ']']) {
        return Err("a ? or [ ] wildcard");
    }
    Ok(vec![p.as_str().to_string()])
}

/// The string the source matches an exclusion pattern against, per host
/// kind, and how lanternfish's repository path relates to it (measured,
/// Sourcebot v5.1.16; design §5.1.5, "Verified dialect").
#[derive(Debug, Clone, Copy)]
pub struct Target {
    /// Every source string has exactly this many segments (GitHub and
    /// Gitea `owner/repo`: 2; Bitbucket Cloud `workspace/PROJECTKEY/slug`:
    /// 3; Azure DevOps `project/repo`: 2, a project name: 1). `None`: at
    /// least `min` and at most `max`.
    pub depth: Option<usize>,
    pub min: usize,
    pub max: Option<usize>,
    /// Bitbucket Cloud: the source's middle segment (the project key) is
    /// not in lanternfish's path `workspace/slug`, so it is dropped (read
    /// as any project).
    pub drop_middle: bool,
    /// An Azure DevOps project pattern: lanternfish's path is
    /// `project/repo`, so `/*` follows the translated project.
    pub project: bool,
    /// The generated policy ignores letter case: lanternfish's path may be
    /// spelled in another case than the host's canonical name, which the
    /// source compares case-sensitively (GitHub's configured owner,
    /// Bitbucket's configured workspace).
    pub ignore_case: bool,
    /// lanternfish indexes names with a segment starting with `.` on this
    /// kind (every kind but Azure DevOps, whose adapter refuses them).
    pub dot_names: bool,
}

/// One segment, widened to the policy dialect: `?` and a `[…]` class
/// become `*`, and runs of `*` become one. A `**` segment stays.
fn widen_seg(seg: &str) -> String {
    if seg == "**" {
        return seg.into();
    }
    let mut out = String::new();
    let mut chars = seg.chars();
    while let Some(c) = chars.next() {
        let w = match c {
            '?' => '*',
            // The grammar refuses an empty class, so the first `]` closes it.
            '[' => {
                for d in chars.by_ref() {
                    if d == ']' {
                        break;
                    }
                }
                '*'
            }
            c => c,
        };
        if !(w == '*' && out.ends_with('*')) {
            out.push(w);
        }
    }
    out
}

/// Every way of giving each `**` segment a whole number of `*` segments so
/// that the alternative has the target's segment count; for a kind without
/// a fixed depth, the alternative as it is when its count can be in range.
/// Empty: the alternative can never match the source's string (dead).
fn fit(segs: &[String], t: &Target) -> Vec<Vec<String>> {
    let k = segs.iter().filter(|s| *s == "**").count();
    let n = segs.len() - k;
    if t.max.is_some_and(|m| n > m) {
        return Vec::new();
    }
    let Some(d) = t.depth else {
        return if k > 0 || n >= t.min {
            vec![segs.to_vec()]
        } else {
            Vec::new()
        };
    };
    if n > d || (k == 0 && n != d) {
        return Vec::new();
    }
    // Compositions of `d - n` into `k` parts (d is at most 3, k at most 4).
    let mut parts: Vec<Vec<usize>> = vec![Vec::new()];
    for i in 0..k {
        let mut next = Vec::new();
        for p in parts {
            let used: usize = p.iter().sum();
            let left = d - n - used;
            if i + 1 == k {
                let mut q = p.clone();
                q.push(left);
                next.push(q);
            } else {
                for x in 0..=left {
                    let mut q = p.clone();
                    q.push(x);
                    next.push(q);
                }
            }
        }
        parts = next;
    }
    parts
        .into_iter()
        .map(|p| {
            let mut v = Vec::with_capacity(d);
            let mut j = 0;
            for s in segs {
                if s == "**" {
                    v.extend(std::iter::repeat_n("*".to_string(), p[j]));
                    j += 1;
                } else {
                    v.push(s.clone());
                }
            }
            v
        })
        .collect()
}

/// The fitted, widened forms of a pattern on a target.
fn fitted(p: &Pat, t: &Target) -> Vec<Vec<String>> {
    let segs: Vec<String> = p.as_str().split('/').map(widen_seg).collect();
    fit(&segs, t)
}

/// An exclusion pattern → policy globs that match at least every
/// lanternfish path whose source string the pattern matches (§5.1.5).
/// `?` and classes become `*`, `*` and whole-segment `**`
/// stay (the policy's dialect), a fixed-depth kind gives each `**` the
/// segments that make the count right, Bitbucket's project segment is
/// dropped, and an Azure DevOps project gets `/*`. An empty result means
/// the pattern can never match the source's string on this kind (a dead
/// pattern: the source excluded nothing with it).
pub fn exclusion(p: &Pat, t: &Target) -> Result<Vec<PGlob>, &'static str> {
    let mut out = BTreeSet::new();
    for mut f in fitted(p, t) {
        if t.drop_middle {
            f.remove(1);
        }
        if t.project {
            f.push("*".into());
        }
        let g = f.join("/");
        if !parse_ok(&g) {
            return Err("a form the policy cannot express");
        }
        out.insert(PGlob::new(g));
        if out.len() > MAX_VARIANTS {
            return Err("more forms than a policy can cover");
        }
    }
    Ok(out.into_iter().collect())
}

/// Why an exclusion's globs may match more repositories than the pattern
/// does in the source (fixed texts).
pub const R_CASE: &str = "the generated policy ignores letter case, because lanternfish's name \
     for a repository may be spelled in another case than the host's canonical name that the \
     source compares case-sensitively; so it also excludes a repository whose name differs from \
     the pattern only in letter case";
pub const R_QMARK: &str = "? is translated as * (any run of characters)";
pub const R_CLASS: &str = "[ ] is translated as * (any run of characters)";
pub const R_DOT: &str = "a wildcard (*, ? or **) at the start of a segment also matches names \
     that start with a dot, which the source skips (for example acme/.github)";
pub const R_KEY: &str = "lanternfish does not see a Bitbucket repository's project, so the \
     project part (the middle segment) is read as any project";

/// The exactness rules (design §5.1.5), decided from the pattern's form
/// and the target alone, never by testing names. An empty result means
/// EXACT: the globs [`exclusion`] gives match precisely the lanternfish
/// paths whose source string the pattern matches. Otherwise each reason
/// that applies:
/// - the policy ignores case and the pattern has a letter: [`R_CASE`];
/// - `?` ([`R_QMARK`]), a class ([`R_CLASS`]): translated as `*`;
/// - a segment that starts with `*` or `?` (so also `**`) where dot names
///   are indexed, other than Bitbucket's dropped project segment:
///   [`R_DOT`];
/// - a Bitbucket project segment other than `*`: [`R_KEY`].
///
/// Work: linear in the pattern's length.
pub fn inexact_reasons(p: &Pat, t: &Target) -> Vec<&'static str> {
    let s = p.as_str();
    let mut out: Vec<&'static str> = Vec::new();
    let mut add = |r: &'static str| {
        if !out.contains(&r) {
            out.push(r);
        }
    };
    if t.ignore_case && s.bytes().any(|b| b.is_ascii_alphabetic()) {
        add(R_CASE);
    }
    if s.contains('?') {
        add(R_QMARK);
    }
    if s.contains('[') {
        add(R_CLASS);
    }
    if t.dot_names {
        let segs: Vec<&str> = s.split('/').collect();
        // Bitbucket's project segment is dropped, and project keys never
        // start with a dot.
        let key_seg = t.drop_middle && segs.len() == 3 && !segs.contains(&"**");
        for (i, seg) in segs.iter().enumerate() {
            if seg.starts_with(['*', '?']) && !(key_seg && i == 1) {
                add(R_DOT);
            }
        }
    }
    if t.drop_middle
        && fitted(p, t)
            .iter()
            .any(|f| f.get(1).is_some_and(|m| m != "*"))
    {
        add(R_KEY);
    }
    out
}

/// Whether the source matches `text` with the pattern (the dialect as
/// measured, Sourcebot v5.1.16: micromatch 4.0.8 `isMatch` with no
/// options), for the patterns the grammar accepts:
/// - text equal to the pattern matches, whatever it holds;
/// - `*` any run within one segment, which cannot be
///   empty when it is the whole last segment; a pattern ending in `*` also
///   takes one trailing `/`; `?` one UTF-16 unit; `[…]` one unit of its
///   class; `**` as a whole segment zero or more segments;
/// - the dot rule: a segment of the pattern that starts with `*` or `?`
///   (so also `**`) never matches a segment starting with `.`; any other
///   construct (a literal, a class) may; a text segment `.`
///   or `..` is matched by no segment with a wildcard;
/// - letter case is significant; `fold` folds ASCII case on both sides
///   (for a host whose lanternfish path may be spelled in another case).
///
/// Used to tell an exclusion's intended matches from those its translation
/// adds (§5.1.5); it never decides what is indexed. `tests/sb_import_exact.rs`
/// checks it against every measured row the grammar accepts.
pub fn source_matches(p: &Pat, text: &str, fold: bool) -> bool {
    let ps = p.as_str();
    if if fold {
        ps.eq_ignore_ascii_case(text)
    } else {
        ps == text
    } {
        return true;
    }
    let dot: Vec<bool> = ps.split('/').map(|s| s.starts_with(['*', '?'])).collect();
    let mut texts = vec![text];
    if ps.ends_with('*') {
        if let Some(t) = text.strip_suffix('/') {
            texts.push(t);
        }
    }
    texts.iter().any(|t| {
        let parts: Vec<Vec<u16>> = t.split('/').map(|s| s.encode_utf16().collect()).collect();
        let segs: Vec<&[u8]> = ps.split('/').map(str::as_bytes).collect();
        source_segs(&segs, &dot, &parts, fold)
    })
}

/// Whether a text segment is `.` or `..`, which no wildcard matches.
fn dot_seg(t: &[u16]) -> bool {
    let d = u16::from(b'.');
    t == [d] || t == [d, d]
}

/// Segment-level match with `**` as zero or more whole segments that do
/// not start with `.`: a dynamic programme over (pattern segment, text
/// segment), `O(|p| * |s|)` segment matches.
fn source_segs(p: &[&[u8]], dot: &[bool], s: &[Vec<u16>], fold: bool) -> bool {
    let dotted = |t: &[u16]| t.first() == Some(&u16::from(b'.'));
    let mut ok = vec![false; s.len() + 1];
    ok[0] = true;
    for (i, seg) in p.iter().enumerate() {
        let mut next = vec![false; s.len() + 1];
        if *seg == b"**" {
            for j in 0..=s.len() {
                if ok[j] {
                    next[j] = true;
                    let mut k = j;
                    while k < s.len() && !dotted(&s[k]) {
                        k += 1;
                        next[k] = true;
                    }
                }
            }
        } else {
            let last = i + 1 == p.len();
            for j in 0..s.len() {
                if !ok[j] || (dot[i] && dotted(&s[j])) {
                    continue;
                }
                if last && *seg == b"*" && s[j].is_empty() {
                    continue;
                }
                if dot_seg(&s[j]) && seg.iter().any(|b| matches!(b, b'*' | b'?' | b'[')) {
                    continue;
                }
                if source_seg(seg, &s[j], fold) {
                    next[j + 1] = true;
                }
            }
        }
        ok = next;
    }
    ok[s.len()]
}

/// One `?` or `[…]` token at `p[i]` against one UTF-16 unit `c`:
/// `Some((matched, next index))`, `None` when the class is unterminated.
/// The pattern is ASCII (the grammar), so a non-ASCII unit matches `?` and
/// no class.
fn one_unit(p: &[u8], i: usize, c: u16, fold: bool) -> Option<(bool, usize)> {
    let low = |b: u8| if fold { b.to_ascii_lowercase() } else { b };
    if p[i] == b'?' {
        return Some((true, i + 1));
    }
    let ascii = c < 128;
    let c = low(if ascii { c as u8 } else { 0 });
    let mut k = i + 1;
    let mut hit = false;
    let mut first = true;
    loop {
        let &a = p.get(k)?;
        if a == b']' && !first {
            break;
        }
        first = false;
        let a = low(a);
        if p.get(k + 1) == Some(&b'-') && p.get(k + 2).is_some_and(|b| *b != b']') {
            let z = low(p[k + 2]);
            hit |= ascii && a <= c && c <= z;
            k += 3;
        } else {
            hit |= ascii && a == c;
            k += 1;
        }
    }
    Some((hit, k + 1))
}

/// One segment: `*`, `?`, `[…]` and literal bytes of the (ASCII) pattern
/// against the UTF-16 units of a text segment. Two-pointer matching that
/// backtracks only to the last `*` (correct when every other token matches
/// exactly one unit), so the work is `O(|p| * |s|)`.
fn source_seg(p: &[u8], s: &[u16], fold: bool) -> bool {
    let low = |b: u8| if fold { b.to_ascii_lowercase() } else { b };
    let (mut pi, mut si) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    loop {
        if si == s.len() {
            return p[pi..].iter().all(|&b| b == b'*');
        }
        let step = match p.get(pi) {
            Some(b'*') => {
                star = Some((pi + 1, si));
                pi += 1;
                continue;
            }
            Some(b'?' | b'[') => match one_unit(p, pi, s[si], fold) {
                None => return false,
                Some((true, n)) => Some(n),
                Some((false, _)) => None,
            },
            Some(&a) if s[si] < 128 && low(a) == low(s[si] as u8) => Some(pi + 1),
            _ => None,
        };
        match (step, star) {
            (Some(n), _) => {
                pi = n;
                si += 1;
            }
            (None, Some((sp, ss))) => {
                pi = sp;
                si = ss + 1;
                star = Some((sp, ss + 1));
            }
            (None, None) => return false,
        }
    }
}

/// Branch or tag pattern → full ref glob (the policy matches the full
/// ref, the source the short name; the prefix makes them the same).
pub fn ref_glob(prefix: &str, p: &Pat) -> Result<Vec<PGlob>, &'static str> {
    let mut out = Vec::new();
    for g in ref_less(p)? {
        let full = format!("{prefix}{g}");
        if !parse_ok(&full) {
            return Err("a form the policy cannot express");
        }
        out.push(PGlob::new(full));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strs(v: Vec<PGlob>) -> Vec<String> {
        v.into_iter().map(|g| g.0).collect()
    }
    fn rg(prefix: &str, s: &str) -> Result<Vec<String>, &'static str> {
        ref_glob(prefix, &Pat::check(s)?).map(strs)
    }
    /// Literal names: letters and numbers of any script, never a combining
    /// mark (general category M) and never a character the table's Unicode
    /// version does not assign (round 6).
    #[test]
    fn literal_names_refuse_every_combining_mark() {
        for ok in [
            "caf\u{e9}",
            "\u{915}\u{92e}\u{932}",
            "\u{6f22}\u{5b57}",
            "\u{661}\u{662}",
            "x\u{2163}",
        ] {
            assert!(literal_seg(ok), "{ok:?}");
        }
        for bad in [
            "cafe\u{301}",
            "\u{430}\u{345}",
            "\u{915}\u{94d}",
            "\u{915}\u{93f}",
            "\u{e01}\u{e31}",
            "x\u{20dd}",
            "x\u{1ab0}",
            "x\u{e0100}",
            "x\u{378}",
            "x\u{10ffff}",
        ] {
            assert!(!literal_seg(bad), "{bad:?}");
        }
        // The table is sorted and disjoint, outside ASCII, and holds no mark
        // the standard library calls alphanumeric (U+0345, U+0903).
        let t = super::super::letters_table::LN;
        assert!(
            t.windows(2).all(|w| w[0].1 < w[1].0) && t.iter().all(|r| r.0 >= 0x80 && r.0 <= r.1)
        );
        for m in ['\u{345}', '\u{903}', '\u{93f}', '\u{e31}'] {
            assert!(m.is_alphanumeric() && !letter_or_number(m), "{m:?}");
        }
        assert_eq!(super::super::letters_table::VERSION, "16.0.0");
    }

    /// The grammar: accepted shapes, and every refused construct.
    #[test]
    fn grammar_allowlist() {
        for ok in [
            "acme/web",
            "acme/*",
            "acme/**",
            "**/x",
            "a/b/c",
            "acme/legacy-?",
            "acme/[a-c]x",
            "acme/[0-9A-Z_.]x",
            "Tools.v2_x-y",
            "x",
            "o/*a*b*c*",
            "**/a*/x",
            "a/**",
            "?/**",
            "[ab]/**",
            "**/**",
        ] {
            assert!(Pat::check(ok).is_ok(), "{ok:?}: {:?}", Pat::check(ok));
        }
        for (bad, why) in [
            ("", "empty"),
            ("acme/repo-{1..3}", "brace"),
            ("acme/{web,api}", "separate patterns"),
            ("acme/{x,**}", "brace"),
            ("acme/{*,x}*", "brace"),
            ("acme/{web}", "brace"),
            ("acme/a}b", "brace"),
            ("acme/a,b", "comma"),
            ("acme/(web|api)", "paren"),
            ("acme/web|api", "|"),
            ("*/**", "right after a segment that holds a *"),
            ("v*/**", "right after"),
            ("a/K*/**", "right after"),
            ("[a]*/**", "right after"),
            ("**/a*/**", "right after"),
            ("a*/**/**", "right after"),
            ("!acme/x", "negation"),
            ("acme/+(a)", "extended"),
            ("acme/@(a)", "extended"),
            ("acme/a\\b", "backslash"),
            ("./acme/web", "./"),
            ("/acme/web", "leading /"),
            ("acme/web/", "trailing /"),
            ("acme//web", "empty path segment"),
            ("acme/./web", ". or .."),
            ("acme/../web", ". or .."),
            ("..", ". or .."),
            ("acme/v2.**", "** inside"),
            ("acme/**x", "** inside"),
            ("acme/[!a]x", "negation"),
            ("acme/[^a]x", "outside letters"),
            ("acme/[]x", "empty"),
            ("acme/[ab", "unterminated"),
            ("acme/a]b", "unbalanced ]"),
            ("acme/[a-]x", "not a range"),
            ("acme/[-a]x", "not a range"),
            ("acme/[z-a]x", "in order"),
            ("acme/[a-Z]x", "in order"),
            ("acme/[*]x", "inside a [ ] class"),
            ("acme/a b", "space"),
            ("acme/a~b", "outside letters"),
            ("acme/a\tb", "control"),
            ("acme/plat\u{202e}form", "outside ASCII"),
            ("acme/a\u{200b}b", "outside ASCII"),
            ("acme/a\u{2067}b", "outside ASCII"),
            ("acme/a\u{2028}b", "outside ASCII"),
            ("acme/a\u{a0}b", "outside ASCII"),
            ("acme/caf\u{e9}", "outside ASCII"),
            ("o/a*b*c*d*e*", "more than four"),
            ("**/**/**/**/*", "more than four"),
        ] {
            let why_got = Pat::check(bad).expect_err(bad);
            assert!(why_got.contains(why), "{bad:?}: {why_got:?} lacks {why:?}");
            assert!(bad.len() < 4 || !why_got.contains(bad), "echoed: {bad:?}");
        }
        assert!(Pat::check(&"a".repeat(513)).is_err());
    }

    #[test]
    fn ref_direction() {
        assert_eq!(
            rg("refs/heads/", "release/*").unwrap(),
            vec!["refs/heads/release/*"]
        );
        // `**` matches zero or more segments in both dialects (measured).
        assert_eq!(
            rg("refs/heads/", "release/**").unwrap(),
            vec!["refs/heads/release/**"]
        );
        for bad in ["rel?", "rel[ab]"] {
            assert!(rg("refs/heads/", bad).is_err(), "{bad:?}");
        }
    }

    fn tg(depth: Option<usize>) -> Target {
        Target {
            depth,
            min: 1,
            max: None,
            drop_middle: false,
            project: false,
            ignore_case: false,
            dot_names: true,
        }
    }
    fn ex(s: &str, t: &Target) -> Vec<String> {
        strs(exclusion(&Pat::check(s).unwrap(), t).unwrap())
    }

    #[test]
    fn exclusion_translation() {
        let two = tg(Some(2));
        assert_eq!(ex("org/a?c", &two), vec!["org/a*c"]);
        assert_eq!(ex("org/[xy]-*", &two), vec!["org/*-*"]);
        assert_eq!(ex("org/**", &two), vec!["org/*"]);
        assert_eq!(ex("**", &two), vec!["*/*"]);
        assert_eq!(ex("**/x/**", &two), vec!["*/x", "x/*"]);
        // Dead on a fixed depth: the hostname or organisation prefix, a
        // short pattern.
        for dead in ["github.com/acme/web", "contoso/Proj/x", "acme", "*"] {
            assert!(ex(dead, &two).is_empty(), "{dead}");
        }
        let bbc = Target {
            drop_middle: true,
            ignore_case: true,
            ..tg(Some(3))
        };
        assert_eq!(ex("acme/*/x", &bbc), vec!["acme/x"]);
        assert_eq!(ex("acme/KEY/x", &bbc), vec!["acme/x"]);
        assert_eq!(ex("acme/**", &bbc), vec!["acme/*"]);
        assert!(ex("acme/x", &bbc).is_empty());
        assert!(ex("acme/*", &bbc).is_empty());
        let proj = Target {
            project: true,
            ..tg(Some(1))
        };
        assert_eq!(ex("Legacy*", &proj), vec!["Legacy*/*"]);
        assert!(ex("contoso/Proj", &proj).is_empty());
        let gl = Target {
            min: 2,
            max: Some(21),
            ..tg(None)
        };
        assert!(ex("acme", &gl).is_empty());
        assert_eq!(ex("acme/**", &gl), vec!["acme/**"]);
        for p in ["org/a*b", "*/x", "a/*/b*", "**/x/**"] {
            for g in ex(p, &two) {
                assert!(Glob::parse(&g).is_ok(), "{g}");
            }
        }
    }

    #[test]
    fn exactness_reasons() {
        let r = |s: &str, t: &Target| inexact_reasons(&Pat::check(s).unwrap(), t);
        let two = tg(Some(2));
        assert!(r("acme/web-*", &two).is_empty());
        assert_eq!(r("acme/*", &two), vec![R_DOT]);
        assert_eq!(r("acme/we?", &two), vec![R_QMARK]);
        let gh = Target {
            ignore_case: true,
            ..two
        };
        assert_eq!(r("acme/web", &gh), vec![R_CASE]);
        assert!(r("12/34", &gh).is_empty());
        let bbc = Target {
            drop_middle: true,
            ..tg(Some(3))
        };
        assert!(r("acme/*/x", &bbc).is_empty());
        assert_eq!(r("acme/KEY/x", &bbc), vec![R_KEY]);
        let ado = Target {
            dot_names: false,
            ..two
        };
        assert!(r("Proj/*", &ado).is_empty());
    }

    #[test]
    fn source_reading() {
        let m = |p: &str, n: &str| source_matches(&Pat::check(p).expect(p), n, false);
        for (p, n) in [
            ("acme/legacy-?", "acme/legacy-1"),
            ("group/**", "group/a/b"),
            ("group/**/x", "group/x"),
            ("acme/**", "acme"),
            ("acme/.*", "acme/.github"),
            ("**/.github", ".github"),
            ("acme/[.]x", "acme/.x"),
            ("acme/*", "acme/web/"),
            ("*/web", "/web"),
            ("acme/??", "acme/\u{1f600}"),
        ] {
            assert!(m(p, n), "{p} {n}");
        }
        for (p, n) in [
            ("Acme/Web", "acme/web"),
            ("acme/*", "acme/.github"),
            ("**", "acme/.github"),
            ("acme/**", "acme/a/.b"),
            ("?github", ".github"),
            ("acme/*", "acme/"),
            ("g*/*", "acme/web"),
            ("acme*", "acme/web"),
            ("acme/?", "acme/\u{1f600}"),
        ] {
            assert!(!m(p, n), "{p} {n}");
        }
        assert!(source_matches(
            &Pat::check("Acme/Web").unwrap(),
            "acme/web",
            true
        ));
        // `?` and a class read one UTF-16 unit.
        assert!(m("Proj/caf?", "Proj/caf\u{e9}"));
        assert!(!m("Proj/caf??", "Proj/caf\u{e9}"));
    }
}
