//! A small, bounded version comparator and range model, used for
//! version-compatibility notes (declared constraint vs published version) and
//! for the `version_range` filter of `find_dependents`.
//!
//! It is deliberately approximate: every ecosystem's range grammar is mapped
//! onto a union of half-open intervals over a common version order (numeric
//! components, then a pre-release tag that sorts below the release). Anything
//! it does not understand yields `None`, which callers report as `unknown`
//! rather than guessing. All inputs are untrusted; nothing here panics and
//! every loop is bounded by the input length.

use std::cmp::Ordering;

use crate::model::Ecosystem;

/// Longest constraint or version string we look at.
const MAX_LEN: usize = 256;
/// Most numeric components kept.
const MAX_PARTS: usize = 6;
/// Most alternatives (`||`, `,`-unions) per range.
const MAX_ALTERNATIVES: usize = 16;

/// A parsed version: numeric components plus an optional pre-release tag.
/// Equality is by order (`1.2 == 1.2.0`).
#[derive(Debug, Clone)]
pub struct Version {
    nums: Vec<u64>,
    pre: Option<String>,
    /// PEP 440 post-release number (`1.0.post2`): after the release, before
    /// the next one.
    post: Option<u64>,
}

impl Version {
    /// Parse `1.2.3`, `v1.2.3-rc.1`, `5.0.0-SNAPSHOT`, `2.31.0rc1`,
    /// `1.2.3+build`. Leading `v`/`=` and build metadata are ignored.
    pub fn parse(raw: &str) -> Option<Version> {
        let s = raw.trim();
        if s.is_empty() || s.len() > MAX_LEN {
            return None;
        }
        let s = s.trim_start_matches('=').trim_start();
        let s = s.strip_prefix(['v', 'V']).unwrap_or(s);
        let s = s.split('+').next().unwrap_or(s);
        let mut nums = Vec::new();
        let mut rest = s;
        loop {
            let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 || digits > 18 {
                return if nums.is_empty() {
                    None
                } else {
                    finish(nums, rest)
                };
            }
            let n: u64 = rest[..digits].parse().ok()?;
            if nums.len() < MAX_PARTS {
                nums.push(n);
            }
            rest = &rest[digits..];
            match rest.as_bytes().first() {
                Some(b'.') if rest.as_bytes().get(1).is_some_and(u8::is_ascii_digit) => {
                    rest = &rest[1..];
                }
                _ => return finish(nums, rest),
            }
        }
    }

    /// The numeric component at `i`, 0 when absent.
    fn part(&self, i: usize) -> u64 {
        self.nums.get(i).copied().unwrap_or(0)
    }

    fn from_parts(nums: Vec<u64>) -> Version {
        Version {
            nums,
            pre: None,
            post: None,
        }
    }

    /// Whether this is a pre-release (`-rc1`, `-SNAPSHOT`, ...).
    pub fn is_prerelease(&self) -> bool {
        self.pre.is_some()
    }
}

fn finish(nums: Vec<u64>, rest: &str) -> Option<Version> {
    let tag = rest.trim_start_matches(['-', '.', '_']);
    // PEP 440 post-release: `.post1`, `-post2`, `post` (= post0).
    if let Some(n) = tag
        .to_ascii_lowercase()
        .strip_prefix("post")
        .map(|n| n.trim_start_matches(['.', '-', '_']).to_string())
    {
        if n.is_empty() || (n.len() <= 18 && n.bytes().all(|b| b.is_ascii_digit())) {
            return Some(Version {
                nums,
                pre: None,
                post: Some(n.parse().unwrap_or(0)),
            });
        }
    }
    let pre = if tag.is_empty() {
        None
    } else if tag
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-._".contains(c))
    {
        // Maven `.Final` / `.RELEASE` / `-GA` are releases, not pre-releases.
        let lower = tag.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "final" | "release" | "ga" | "jre" | "android"
        ) {
            None
        } else {
            Some(lower)
        }
    } else {
        return None;
    };
    Some(Version {
        nums,
        pre,
        post: None,
    })
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        let n = self.nums.len().max(other.nums.len());
        for i in 0..n {
            match self.part(i).cmp(&other.part(i)) {
                Ordering::Equal => {}
                o => return o,
            }
        }
        match (&self.pre, &other.pre) {
            (None, None) => self.post.cmp(&other.post),
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(a), Some(b)) => pre_cmp(a, b),
        }
    }
}

/// Pre-release tags compared identifier by identifier (SemVer 2.0 §11,
/// also right for PEP 440 `rc1` / `rc10`): runs of digits compare
/// numerically and below letters, letters compare as text, and a tag that
/// is a prefix of another sorts first.
fn pre_cmp(a: &str, b: &str) -> Ordering {
    fn runs(s: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let b = s.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if matches!(b[i], b'.' | b'-' | b'_') {
                i += 1;
                continue;
            }
            let digit = b[i].is_ascii_digit();
            let start = i;
            while i < b.len()
                && !matches!(b[i], b'.' | b'-' | b'_')
                && b[i].is_ascii_digit() == digit
            {
                i += 1;
            }
            out.push(&s[start..i]);
        }
        out
    }
    let (ra, rb) = (runs(a), runs(b));
    for (x, y) in ra.iter().zip(&rb) {
        let xd = x.bytes().all(|c| c.is_ascii_digit());
        let yd = y.bytes().all(|c| c.is_ascii_digit());
        let o = match (xd, yd) {
            (true, true) => {
                let (xt, yt) = (x.trim_start_matches('0'), y.trim_start_matches('0'));
                xt.len().cmp(&yt.len()).then_with(|| xt.cmp(yt))
            }
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => x.cmp(y),
        };
        if o != Ordering::Equal {
            return o;
        }
    }
    ra.len().cmp(&rb.len())
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Version {}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// One end of an [`Interval`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bound {
    /// The version.
    pub v: Version,
    /// Whether the bound itself is in the interval.
    pub inclusive: bool,
}

/// A contiguous set of versions; `None` ends are unbounded.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Interval {
    /// Lower end.
    pub lo: Option<Bound>,
    /// Upper end.
    pub hi: Option<Bound>,
}

impl Interval {
    fn exact(v: Version) -> Interval {
        Interval {
            lo: Some(Bound {
                v: v.clone(),
                inclusive: true,
            }),
            hi: Some(Bound { v, inclusive: true }),
        }
    }

    fn half_open(lo: Version, hi: Version) -> Interval {
        Interval {
            lo: Some(Bound {
                v: lo,
                inclusive: true,
            }),
            hi: Some(Bound {
                v: hi,
                inclusive: false,
            }),
        }
    }

    /// Whether `v` is inside.
    pub fn contains(&self, v: &Version) -> bool {
        let lo_ok = self.lo.as_ref().is_none_or(|b| match v.cmp(&b.v) {
            Ordering::Greater => true,
            Ordering::Equal => b.inclusive,
            Ordering::Less => false,
        });
        let hi_ok = self.hi.as_ref().is_none_or(|b| match v.cmp(&b.v) {
            Ordering::Less => true,
            Ordering::Equal => b.inclusive,
            Ordering::Greater => false,
        });
        lo_ok && hi_ok
    }

    /// Whether `inner` is a subset of `self`.
    fn covers(&self, inner: &Interval) -> bool {
        let lo_ok = match (&self.lo, &inner.lo) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(o), Some(i)) => match o.v.cmp(&i.v) {
                Ordering::Less => true,
                Ordering::Equal => o.inclusive || !i.inclusive,
                Ordering::Greater => false,
            },
        };
        let hi_ok = match (&self.hi, &inner.hi) {
            (None, _) => true,
            (Some(_), None) => false,
            (Some(o), Some(i)) => match o.v.cmp(&i.v) {
                Ordering::Greater => true,
                Ordering::Equal => o.inclusive || !i.inclusive,
                Ordering::Less => false,
            },
        };
        lo_ok && hi_ok
    }

    fn intersect(&self, other: &Interval) -> Option<Interval> {
        let lo = max_lo(self.lo.clone(), other.lo.clone());
        let hi = min_hi(self.hi.clone(), other.hi.clone());
        if let (Some(l), Some(h)) = (&lo, &hi) {
            match l.v.cmp(&h.v) {
                Ordering::Greater => return None,
                Ordering::Equal if !(l.inclusive && h.inclusive) => return None,
                _ => {}
            }
        }
        Some(Interval { lo, hi })
    }
}

fn max_lo(a: Option<Bound>, b: Option<Bound>) -> Option<Bound> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(a), Some(b)) => Some(match a.v.cmp(&b.v) {
            Ordering::Greater => a,
            Ordering::Less => b,
            Ordering::Equal => Bound {
                v: a.v,
                inclusive: a.inclusive && b.inclusive,
            },
        }),
    }
}

fn min_hi(a: Option<Bound>, b: Option<Bound>) -> Option<Bound> {
    match (a, b) {
        (None, x) | (x, None) => x,
        (Some(a), Some(b)) => Some(match a.v.cmp(&b.v) {
            Ordering::Less => a,
            Ordering::Greater => b,
            Ordering::Equal => Bound {
                v: a.v,
                inclusive: a.inclusive && b.inclusive,
            },
        }),
    }
}

/// A union of intervals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Range(pub Vec<Interval>);

impl Range {
    /// Whether `v` satisfies the range.
    pub fn contains(&self, v: &Version) -> bool {
        self.0.iter().any(|i| i.contains(v))
    }

    /// Whether some version satisfies both ranges.
    pub fn intersects(&self, other: &Range) -> bool {
        self.0
            .iter()
            .any(|a| other.0.iter().any(|b| a.intersect(b).is_some()))
    }

    /// Whether every version of `self` satisfies `other`. Conservative:
    /// each interval of `self` must sit inside one interval of `other`, so
    /// a union that only jointly covers an interval answers `false`.
    pub fn within(&self, other: &Range) -> bool {
        !self.0.is_empty() && self.0.iter().all(|a| other.0.iter().any(|b| b.covers(a)))
    }

    /// Where `v` lies relative to the range: inside, above or below it.
    pub fn relation(&self, v: &Version) -> Relation {
        if self.contains(v) {
            return Relation::Within;
        }
        let below_all = self.0.iter().all(|i| {
            i.lo.as_ref()
                .is_some_and(|b| v < &b.v || (v == &b.v && !b.inclusive))
        });
        if below_all {
            Relation::Below
        } else {
            Relation::Above
        }
    }
}

/// Where a version lies relative to a range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relation {
    /// Satisfies it.
    Within,
    /// Older than everything allowed.
    Below,
    /// Newer than allowed (or between alternatives).
    Above,
}

/// Parse a constraint in `ecosystem`'s grammar into a [`Range`]. `None` means
/// "not understood" (property references, dist-tags, git specs, ...).
/// A range a caller asks about (`lf_deps_resolved_versions`' `range`): the
/// ecosystem's own grammar, and for Go, whose manifests have no range
/// syntax, npm-style comparators over `v`-prefixed versions
/// (`>=v0.38.0`, `>=0.38.0 <0.40.0`).
pub fn parse_query_range(ecosystem: Ecosystem, raw: &str) -> Option<Range> {
    if ecosystem == Ecosystem::Go && raw.trim_start().starts_with(['<', '>', '=', '~', '^']) {
        let mut out = String::with_capacity(raw.len());
        let mut prev: Option<char> = None;
        let mut it = raw.chars().peekable();
        while let Some(c) = it.next() {
            let starts_version = c == 'v'
                && it.peek().is_some_and(char::is_ascii_digit)
                && prev.is_none_or(|p| !p.is_ascii_alphanumeric() && p != '.');
            if !starts_version {
                out.push(c);
            }
            prev = Some(c);
        }
        return parse_range(Ecosystem::Npm, &out);
    }
    parse_range(ecosystem, raw)
}

pub fn parse_range(ecosystem: Ecosystem, raw: &str) -> Option<Range> {
    let s = raw.trim();
    if s.is_empty() || s.len() > MAX_LEN || s.contains("${") || s.contains("$(") {
        return None;
    }
    match ecosystem {
        Ecosystem::Npm => alternatives(s.split("||"), |alt| semver_alt(alt, false)),
        Ecosystem::Cargo => semver_alt(s, true).map(|i| Range(vec![i])),
        Ecosystem::Go => go_min(s).map(|i| Range(vec![i])),
        Ecosystem::Maven => maven_range(s, false),
        Ecosystem::Nuget => maven_range(s, true),
        Ecosystem::Pypi => pep440(s).map(|i| Range(vec![i])),
        Ecosystem::Bazel => Version::parse(s).map(|v| Range(vec![Interval::exact(v)])),
        Ecosystem::GitSubmodule => None,
    }
}

fn alternatives<'a>(
    parts: impl Iterator<Item = &'a str>,
    mut f: impl FnMut(&str) -> Option<Interval>,
) -> Option<Range> {
    let mut out = Vec::new();
    for (i, p) in parts.enumerate() {
        if i >= MAX_ALTERNATIVES {
            return None;
        }
        out.push(f(p.trim())?);
    }
    (!out.is_empty()).then_some(Range(out))
}

/// A partial version `1`, `1.2`, `1.x`, `1.2.*`: the given numeric prefix.
fn partial(s: &str) -> Option<Vec<u64>> {
    let s = s.trim().trim_start_matches(['v', 'V', '=']);
    if matches!(s, "*" | "x" | "X" | "") {
        return Some(Vec::new());
    }
    let mut out = Vec::new();
    for seg in s.split('.') {
        if matches!(seg, "*" | "x" | "X") {
            break;
        }
        if seg.is_empty() || seg.len() > 18 || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        out.push(seg.parse().ok()?);
        if out.len() > MAX_PARTS {
            return None;
        }
    }
    Some(out)
}

/// `[lo, next(prefix))` for a numeric prefix bumped at `bump` (0-based).
fn bump_upper(prefix: &[u64], bump: usize) -> Option<Version> {
    let mut nums: Vec<u64> = prefix.iter().take(bump + 1).copied().collect();
    while nums.len() <= bump {
        nums.push(0);
    }
    *nums.get_mut(bump)? = nums.get(bump)?.checked_add(1)?;
    Some(Version::from_parts(nums))
}

fn caret(v: &Version, given: usize) -> Option<Interval> {
    // The first non-zero component among those given is the one that bumps.
    let bump = (0..given.max(1))
        .find(|&i| v.part(i) != 0)
        .unwrap_or(given.max(1) - 1);
    let hi = bump_upper(&v.nums, bump)?;
    Some(Interval::half_open(v.clone(), hi))
}

fn tilde(v: &Version, given: usize) -> Option<Interval> {
    let bump = if given <= 1 { 0 } else { 1 };
    let hi = bump_upper(&v.nums, bump)?;
    Some(Interval::half_open(v.clone(), hi))
}

/// Count of explicit numeric parts in a comparator operand.
fn given_parts(s: &str) -> usize {
    let s = s.trim().trim_start_matches(['v', 'V']);
    let core = s.split(['-', '+']).next().unwrap_or(s);
    core.split('.')
        .take_while(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        .count()
}

/// One semver alternative: space- or comma-separated comparators, or a
/// hyphen range. `bare_is_caret` is Cargo's rule (`1.2` means `^1.2`).
fn semver_alt(s: &str, bare_is_caret: bool) -> Option<Interval> {
    if let Some((a, b)) = s.split_once(" - ") {
        let lo = Version::parse(a)?;
        let hp = partial(b.trim());
        let hi = match hp {
            Some(p) if p.len() < 3 && !p.is_empty() => Bound {
                v: bump_upper(&p, p.len() - 1)?,
                inclusive: false,
            },
            _ => Bound {
                v: Version::parse(b)?,
                inclusive: true,
            },
        };
        return Some(Interval {
            lo: Some(Bound {
                v: lo,
                inclusive: true,
            }),
            hi: Some(hi),
        });
    }
    let mut acc = Interval::default();
    let mut seen = 0usize;
    // Join `>= 1.2` into `>=1.2` by tokenizing on operators.
    let tokens = comparator_tokens(s)?;
    for tok in tokens {
        seen += 1;
        if seen > MAX_ALTERNATIVES {
            return None;
        }
        let i = semver_comparator(&tok, bare_is_caret, true)?;
        acc = acc.intersect(&i)?;
    }
    (seen > 0).then_some(acc)
}

fn comparator_tokens(s: &str) -> Option<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    let mut pending_op = String::new();
    for raw in s.split([' ', ',', '\t']) {
        let t = raw.trim();
        if t.is_empty() {
            continue;
        }
        if t.chars().all(|c| "<>=~^".contains(c)) {
            pending_op.push_str(t);
            continue;
        }
        out.push(format!("{pending_op}{t}"));
        pending_op.clear();
        if out.len() > MAX_ALTERNATIVES {
            return None;
        }
    }
    pending_op.is_empty().then_some(out)
}

/// One comparator. With `partial_bounds` (npm, Cargo), a partial version
/// after `<=` / `>` stands for every version it names: `<=1` is `<2.0.0`,
/// `>1.2` is `>=1.3.0`. PEP 440 pads with zeros instead.
fn semver_comparator(t: &str, bare_is_caret: bool, partial_bounds: bool) -> Option<Interval> {
    let (op, rest) = split_op(t);
    let mut rest = rest.trim();
    let wildcard = rest.split('.').any(|p| matches!(p, "*" | "x" | "X"));
    let stated;
    if wildcard {
        let p = partial(rest)?;
        if p.is_empty() {
            return match op {
                // Nothing is outside "any version". npm takes that for a
                // range that allows nothing; Cargo refuses it.
                "<" | ">" if partial_bounds && !bare_is_caret => Some(Interval {
                    lo: None,
                    hi: Some(Bound {
                        v: Version::parse("0.0.0-0")?,
                        inclusive: false,
                    }),
                }),
                "<" | ">" => None,
                _ => Some(Interval::default()),
            };
        }
        // After an operator, `1.2.*` is the partial version `1.2`.
        let numbers: Vec<String> = p.iter().map(u64::to_string).collect();
        stated = numbers.join(".");
        rest = &stated;
    }
    let given = given_parts(rest);
    let names_all = if wildcard {
        matches!(op, "" | "=" | "==")
    } else {
        op.is_empty() && !bare_is_caret && given < 3 && given > 0
    };
    if names_all {
        // `1.x`, `1.2.*`, or an npm bare partial `1.2`.
        let p = partial(rest)?;
        let hi = bump_upper(&p, p.len().checked_sub(1)?)?;
        return Some(Interval::half_open(Version::from_parts(p), hi));
    }
    if partial_bounds && (1..3).contains(&given) && matches!(op, "=" | "==") {
        // `=1.80` names every 1.80.x.
        let p = partial(rest)?;
        let hi = bump_upper(&p, p.len() - 1)?;
        return Some(Interval::half_open(Version::from_parts(p), hi));
    }
    if partial_bounds && (1..3).contains(&given) && matches!(op, "<=" | ">") {
        let p = partial(rest)?;
        let next = bump_upper(&p, p.len() - 1)?;
        return Some(if op == "<=" {
            Interval {
                lo: None,
                hi: Some(Bound {
                    v: next,
                    inclusive: false,
                }),
            }
        } else {
            Interval {
                lo: Some(Bound {
                    v: next,
                    inclusive: true,
                }),
                hi: None,
            }
        });
    }
    let v = Version::parse(rest)?;
    let b = |inclusive| Bound {
        v: v.clone(),
        inclusive,
    };
    Some(match op {
        "^" => caret(&v, given)?,
        "~" | "~>" => tilde(&v, given)?,
        ">=" => Interval {
            lo: Some(b(true)),
            hi: None,
        },
        ">" => Interval {
            lo: Some(b(false)),
            hi: None,
        },
        "<=" => Interval {
            lo: None,
            hi: Some(b(true)),
        },
        "<" => Interval {
            lo: None,
            hi: Some(b(false)),
        },
        "=" | "==" => Interval::exact(v),
        "" if bare_is_caret => caret(&v, given)?,
        "" => Interval::exact(v),
        _ => return None,
    })
}

fn split_op(t: &str) -> (&str, &str) {
    let n = t
        .char_indices()
        .find(|(_, c)| !"<>=~^!".contains(*c))
        .map_or(t.len(), |(i, _)| i);
    (&t[..n], &t[n..])
}

/// Go `require` versions are minimums under MVS, within one major version.
fn go_min(s: &str) -> Option<Interval> {
    let v = Version::parse(s)?;
    let hi = bump_upper(&v.nums, 0)?;
    Some(Interval::half_open(v, hi))
}

/// Maven (and NuGet) version ranges: `[1.0,2.0)`, `(,1.0]`, `[1.5]`, and
/// comma-joined unions. A bare version is a soft requirement in Maven
/// (treated as exact) and a minimum in NuGet. NuGet floating `1.*` is a
/// wildcard.
fn maven_range(s: &str, nuget: bool) -> Option<Range> {
    if !s.starts_with(['[', '(']) {
        if nuget && s.contains('*') {
            let p = partial(s)?;
            if p.is_empty() {
                return Some(Range(vec![Interval::default()]));
            }
            let hi = bump_upper(&p, p.len() - 1)?;
            return Some(Range(vec![Interval::half_open(Version::from_parts(p), hi)]));
        }
        let v = Version::parse(s)?;
        return Some(Range(vec![if nuget {
            Interval {
                lo: Some(Bound { v, inclusive: true }),
                hi: None,
            }
        } else {
            Interval::exact(v)
        }]));
    }
    let mut out = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        if out.len() >= MAX_ALTERNATIVES {
            return None;
        }
        let open = rest.chars().next()?;
        let close_at = rest.find([']', ')'])?;
        let close = rest[close_at..].chars().next()?;
        let body = &rest[1..close_at];
        let interval = match body.split_once(',') {
            None => {
                let v = Version::parse(body)?;
                if open != '[' || close != ']' {
                    return None;
                }
                Interval::exact(v)
            }
            Some((a, b)) => {
                let lo = if a.trim().is_empty() {
                    None
                } else {
                    Some(Bound {
                        v: Version::parse(a)?,
                        inclusive: open == '[',
                    })
                };
                let hi = if b.trim().is_empty() {
                    None
                } else {
                    Some(Bound {
                        v: Version::parse(b)?,
                        inclusive: close == ']',
                    })
                };
                Interval { lo, hi }
            }
        };
        out.push(interval);
        rest = rest[close_at + 1..].trim_start_matches([',', ' ']);
        if !rest.is_empty() && !rest.starts_with(['[', '(']) {
            return None;
        }
    }
    (!out.is_empty()).then_some(Range(out))
}

/// PEP 440 specifier sets: comma-separated `>=`, `>`, `<=`, `<`, `==`
/// (with `.*`), `~=`, `!=` (ignored: it only punches holes), `===`.
fn pep440(s: &str) -> Option<Interval> {
    let mut acc = Interval::default();
    for (n, clause) in s.split(',').enumerate() {
        if n >= MAX_ALTERNATIVES {
            return None;
        }
        let c = clause.trim();
        if c.is_empty() {
            continue;
        }
        let (op, rest) = split_op(c);
        let rest = rest.trim();
        let i = match op {
            "!=" => continue,
            "==" | "===" if rest.ends_with(".*") => {
                let p = partial(rest.trim_end_matches(".*"))?;
                if p.is_empty() {
                    continue;
                }
                let hi = bump_upper(&p, p.len() - 1)?;
                Interval::half_open(Version::from_parts(p), hi)
            }
            "==" | "===" => Interval::exact(Version::parse(rest)?),
            "~=" => {
                let v = Version::parse(rest)?;
                let given = given_parts(rest);
                if given < 2 {
                    return None;
                }
                let hi = bump_upper(&v.nums, given - 2)?;
                Interval::half_open(v, hi)
            }
            ">=" | ">" | "<=" | "<" => semver_comparator(c, false, false)?,
            "" => Interval::exact(Version::parse(rest)?),
            _ => return None,
        };
        acc = acc.intersect(&i)?;
    }
    Some(acc)
}

/// The outcome of comparing a dependency's constraint (or lock) with what
/// the source repo publishes at its branch HEAD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Compat {
    /// The published version satisfies the declared range / equals the lock.
    Satisfies,
    /// It does not.
    Outside,
    /// Not comparable (no version, unparsed constraint, computed value).
    Unknown,
}

impl Compat {
    /// Stable lowercase name.
    pub fn as_str(self) -> &'static str {
        match self {
            Compat::Satisfies => "satisfies",
            Compat::Outside => "outside",
            Compat::Unknown => "unknown",
        }
    }
}

/// Compare a declared constraint and/or locked version with a published
/// version. Returns the verdict and a one-line note for agents.
pub fn compat(
    ecosystem: Ecosystem,
    constraint: Option<&str>,
    locked: Option<&str>,
    published: Option<&str>,
) -> (Compat, Option<String>) {
    let Some(pub_raw) = published else {
        return (Compat::Unknown, None);
    };
    let Some(pv) = Version::parse(pub_raw) else {
        return (
            Compat::Unknown,
            Some(format!("published@HEAD {pub_raw:?} is not a plain version")),
        );
    };
    if let Some((l, lv)) = locked.and_then(|l| Some((l, Version::parse(l)?))) {
        let rel = match pv.cmp(&lv) {
            Ordering::Equal => {
                return (
                    Compat::Satisfies,
                    Some(format!("locked {l} = published@HEAD {pub_raw}")),
                );
            }
            Ordering::Greater => "newer than",
            Ordering::Less => "older than",
        };
        return (
            Compat::Outside,
            Some(format!("published@HEAD {pub_raw} is {rel} locked {l}")),
        );
    }
    let Some(c) = constraint else {
        return (
            Compat::Unknown,
            Some(format!("no version declared; published@HEAD {pub_raw}")),
        );
    };
    let Some(range) = parse_range(ecosystem, c) else {
        return (
            Compat::Unknown,
            Some(format!(
                "constraint {c:?} not comparable; published@HEAD {pub_raw}"
            )),
        );
    };
    match range.relation(&pv) {
        Relation::Within => (
            Compat::Satisfies,
            Some(format!("declared {c} admits published@HEAD {pub_raw}")),
        ),
        rel => {
            let pre = if pv.is_prerelease() {
                " (a pre-release/snapshot)"
            } else {
                ""
            };
            let side = if rel == Relation::Below {
                "below"
            } else {
                "above"
            };
            (
                Compat::Outside,
                Some(format!(
                    "published@HEAD {pub_raw}{pre} is {side} declared {c}"
                )),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    fn r(e: Ecosystem, s: &str) -> Range {
        parse_range(e, s).unwrap_or_else(|| panic!("{s}"))
    }

    #[test]
    fn versions_order() {
        assert!(v("1.2") == v("1.2.0"));
        assert!(v("1.10.0") > v("1.9.9"));
        assert!(v("5.0.0-SNAPSHOT") < v("5.0.0"));
        assert!(v("2.31.0rc1") < v("2.31.0"));
        assert!(v("v1.2.3") == v("1.2.3"));
        assert!(v("33.0.0-jre") == v("33.0.0"));
        assert!(v("6.0.0.Final") == v("6"));
        assert!(Version::parse("latest").is_none());
        assert!(Version::parse("${x}").is_none());
        assert!(Version::parse("").is_none());
    }

    #[test]
    fn npm_ranges() {
        let n = Ecosystem::Npm;
        assert!(r(n, "^1.6.0").contains(&v("1.7.9")));
        assert!(!r(n, "^1.6.0").contains(&v("2.0.0")));
        assert!(r(n, "^0.2.3").contains(&v("0.2.9")));
        assert!(!r(n, "^0.2.3").contains(&v("0.3.0")));
        assert!(r(n, "~1.2.3").contains(&v("1.2.9")));
        assert!(!r(n, "~1.2.3").contains(&v("1.3.0")));
        assert!(r(n, ">=1.0.0 <2").contains(&v("1.5.0")));
        assert!(r(n, ">= 1.0.0 < 2").contains(&v("1.5.0")));
        assert!(r(n, "1.x || ^3").contains(&v("3.1.0")));
        assert!(!r(n, "1.x || ^3").contains(&v("2.1.0")));
        assert!(r(n, "1.2.3 - 2.3").contains(&v("2.3.9")));
        assert!(r(n, "*").contains(&v("9.9.9")));
        assert!(r(n, "1.2.3").contains(&v("1.2.3")));
        assert!(parse_range(n, "workspace:*").is_none());
        assert!(parse_range(n, "latest").is_none());
    }

    #[test]
    fn cargo_go_pypi_maven_nuget() {
        assert!(r(Ecosystem::Cargo, "1.0").contains(&v("1.0.219")));
        assert!(!r(Ecosystem::Cargo, "1.0").contains(&v("2.0.0")));
        assert!(r(Ecosystem::Cargo, ">=1.2, <1.5").contains(&v("1.4.0")));
        assert!(r(Ecosystem::Cargo, "=1.2.3").contains(&v("1.2.3")));
        assert!(r(Ecosystem::Go, "v0.17.0").contains(&v("v0.18.0")));
        assert!(!r(Ecosystem::Go, "v0.17.0").contains(&v("v0.16.0")));
        let p = Ecosystem::Pypi;
        assert!(r(p, ">=2.31,<3").contains(&v("2.32.3")));
        assert!(r(p, "~=2.2").contains(&v("2.9")));
        assert!(!r(p, "~=2.2").contains(&v("3.0")));
        assert!(r(p, "==1.4.*").contains(&v("1.4.7")));
        assert!(r(p, ">=1, !=1.5").contains(&v("1.5")));
        let m = Ecosystem::Maven;
        assert!(r(m, "[4.12,)").contains(&v("5.0")));
        assert!(!r(m, "(,1.0]").contains(&v("1.0.1")));
        assert!(r(m, "[1.5]").contains(&v("1.5.0")));
        assert!(r(m, "[1,2),[3,4)").contains(&v("3.5")));
        assert!(!r(m, "[1,2),[3,4)").contains(&v("2.5")));
        assert!(r(m, "5.5.1").contains(&v("5.5.1")));
        assert!(parse_range(m, "${okhttp.version}").is_none());
        let g = Ecosystem::Nuget;
        assert!(r(g, "13.0.1").contains(&v("13.0.3")));
        assert!(r(g, "[13.0.1]").contains(&v("13.0.1")));
        assert!(!r(g, "[13.0.1]").contains(&v("13.0.3")));
        assert!(r(g, "13.*").contains(&v("13.0.3")));
    }

    #[test]
    fn intersections() {
        let n = Ecosystem::Npm;
        assert!(r(n, "^1.2").intersects(&r(n, ">=1.5 <3")));
        assert!(!r(n, "^1.2").intersects(&r(n, ">=2")));
        assert!(!r(n, "<1").intersects(&r(n, ">=1")));
        assert!(r(n, "<=1").intersects(&r(n, ">=1")));
    }

    #[test]
    fn compat_notes() {
        let (c, note) = compat(
            Ecosystem::Maven,
            Some("4.12.0"),
            None,
            Some("5.0.0-SNAPSHOT"),
        );
        assert_eq!(c, Compat::Outside);
        assert!(note.unwrap().contains("pre-release"));
        let (c, _) = compat(Ecosystem::Npm, Some("^5.0.0"), Some("5.1.0"), Some("5.1.0"));
        assert_eq!(c, Compat::Satisfies);
        let (c, _) = compat(Ecosystem::Npm, Some("^4"), None, Some("5.1.0"));
        assert_eq!(c, Compat::Outside);
        let (c, _) = compat(Ecosystem::Go, Some("v0.10.0"), None, None);
        assert_eq!(c, Compat::Unknown);
        let (c, _) = compat(Ecosystem::Npm, Some("catalog:"), None, Some("1.0.0"));
        assert_eq!(c, Compat::Unknown);
    }

    #[test]
    fn hostile_inputs_do_not_panic() {
        let long = "9".repeat(10_000);
        let deep = "[".repeat(1000);
        let weird = [
            "",
            " ",
            "^",
            "~",
            ">=",
            "||",
            " - ",
            "[,]",
            "(,)",
            "[1,",
            "1.2.3.4.5.6.7.8.9",
            "99999999999999999999",
            "^18446744073709551615",
            ".*",
            "==.*",
            "~=1",
            "\u{0}\u{ffff}",
            &long,
            &deep,
        ];
        for e in Ecosystem::ALL {
            for s in weird {
                let _ = parse_range(e, s);
                let _ = compat(e, Some(s), Some(s), Some(s));
            }
        }
        // Bumping u64::MAX fails cleanly.
        assert!(parse_range(Ecosystem::Npm, "^18446744073709551615").is_none());
    }

    #[test]
    fn prerelease_identifiers_compare_numerically() {
        let within = |e, r: &str, v: &str| {
            parse_range(e, r)
                .unwrap_or_else(|| panic!("{r}"))
                .contains(&Version::parse(v).unwrap_or_else(|| panic!("{v}")))
        };
        // SemVer §11: beta.15 > beta.8 (was a text comparison).
        assert!(within(Ecosystem::Npm, "^1.2.0-beta.8", "1.2.0-beta.15"));
        assert!(within(Ecosystem::Cargo, "2.0.0-rc.9", "2.0.0-rc.15"));
        assert!(!within(Ecosystem::Npm, "^1.2.0-beta.8", "1.2.0-beta.7"));
        assert!(Version::parse("2.31.0rc10") > Version::parse("2.31.0rc9"));
        assert!(Version::parse("1.0.0-alpha") < Version::parse("1.0.0-alpha.1"));
        assert!(Version::parse("1.0.0-1") < Version::parse("1.0.0-alpha"));
    }

    #[test]
    fn pep440_post_releases_follow_their_release() {
        let p = |s: &str| Version::parse(s).unwrap_or_else(|| panic!("{s}"));
        assert!(p("10.13.0.post1") > p("10.13.0"));
        assert!(p("10.13.0.post1") < p("10.13.1"));
        assert!(p("2.9.0.post0") > p("2.9.0"));
        assert!(!p("2.9.0.post0").is_prerelease());
        let r = parse_range(Ecosystem::Pypi, ">=10.13").expect("range");
        assert!(r.contains(&p("10.13.0.post1")));
        let r = parse_range(Ecosystem::Pypi, "~=2.9.0").expect("range");
        assert!(r.contains(&p("2.9.0.post0")));
    }

    #[test]
    fn partial_versions_after_le_gt_eq_cover_what_they_name() {
        let within = |e, r: &str, v: &str| {
            parse_range(e, r)
                .unwrap_or_else(|| panic!("{r}"))
                .contains(&Version::parse(v).unwrap_or_else(|| panic!("{v}")))
        };
        // Cargo / npm: `<=1` is `<2.0.0`, `>1.2` is `>=1.3.0`, `=1.80` is 1.80.x.
        assert!(within(Ecosystem::Cargo, ">=0.9, <=1", "1.0.6"));
        assert!(!within(Ecosystem::Cargo, ">=0.9, <=1", "2.0.0"));
        assert!(within(Ecosystem::Npm, ">1.2", "1.3.0"));
        assert!(!within(Ecosystem::Npm, ">1.2", "1.2.9"));
        assert!(within(Ecosystem::Cargo, "=1.80", "1.80.1"));
        assert!(!within(Ecosystem::Cargo, "=1.80", "1.81.0"));
        // PEP 440 pads with zeros instead: `<=1` is `<=1.0`.
        assert!(!within(Ecosystem::Pypi, "<=1", "1.0.6"));
    }

    #[test]
    fn an_operator_before_a_wildcard_counts() {
        let within = |e, r: &str, v: &str| {
            parse_range(e, r)
                .unwrap_or_else(|| panic!("{r}"))
                .contains(&Version::parse(v).unwrap_or_else(|| panic!("{v}")))
        };
        for e in [Ecosystem::Npm, Ecosystem::Cargo] {
            for (range, inside, outside) in [
                ("<2.*", "1.9.9", "2.1.0"),
                ("<1.2.x", "1.1.9", "1.2.5"),
                ("<=1.*", "1.5.0", "2.0.0"),
                (">1.*", "2.0.0", "1.5.0"),
                (">1.2.*", "1.3.0", "1.2.9"),
                (">=1.*", "2.5.0", "0.9.0"),
                ("=1.*", "1.5.0", "2.0.0"),
                ("^1.2.*", "1.9.0", "1.1.0"),
                ("^0.2.*", "0.2.9", "0.3.0"),
                ("^0.*", "0.9.0", "1.0.0"),
                ("^0.0.*", "0.0.9", "0.1.0"),
                ("~1.*", "1.9.0", "2.0.0"),
                ("~1.2.*", "1.2.9", "1.3.0"),
                ("1.*", "1.9.0", "2.0.0"),
                (">=1.*, <2.*", "1.9.0", "2.0.0"),
            ] {
                assert!(within(e, range, inside), "{e:?} {range} has {inside}");
                assert!(!within(e, range, outside), "{e:?} {range} lacks {outside}");
            }
        }
        // For npm these allow nothing; Cargo does not take them.
        for range in [">*", "<x", "> X"] {
            assert!(!within(Ecosystem::Npm, range, "1.0.0"), "{range}");
            assert!(!within(Ecosystem::Npm, range, "0.0.0"), "{range}");
            assert!(parse_range(Ecosystem::Cargo, range).is_none(), "{range}");
        }
        for range in [">=*", "<=x", "^*", "~x", "*"] {
            assert!(within(Ecosystem::Npm, range, "1.0.0"), "{range}");
        }
        // PEP 440 pads with zeros here too.
        assert!(within(Ecosystem::Pypi, ">=3.6.*", "3.9"));
        assert!(!within(Ecosystem::Pypi, "<3.*", "3.1"));
        assert!(!within(Ecosystem::Pypi, "<=3.*", "3.1"));
        // What a tool says of a dependency and the version its source has.
        let (c, _) = compat(Ecosystem::Npm, Some(">=1.x"), None, Some("2.5.0"));
        assert_eq!(c, Compat::Satisfies);
        let (c, _) = compat(Ecosystem::Cargo, Some("<2.*"), None, Some("2.1.0"));
        assert_eq!(c, Compat::Outside);
    }
}
