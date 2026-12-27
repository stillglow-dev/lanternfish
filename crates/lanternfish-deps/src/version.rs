//! Versions, their order and their ranges, by each ecosystem's own rules.
//!
//! - [`Version`], [`order`](fn@order): how a version is read and compared.
//! - [`Range`]: a constraint in an ecosystem's grammar, as a union of
//!   intervals over that ecosystem's order. It answers two questions:
//!   [`Range::place`], where a version lies (what a caller who names a range
//!   of versions asks), and [`Range::admits`], whether the ecosystem's own
//!   resolver takes the version for the constraint, which also knows that
//!   `^1` does not take `1.5.0-beta`.
//! - [`Asked`]: the range of a question against what a build file states, by
//!   the rules of the tool that resolves it ([`Rules`]).
//! - [`compat`]: a declared constraint or a lock against what is published.
//!
//! A wrong answer can tell someone that a vulnerable version is safe. So
//! what cannot be read or judged is `None`, which callers report as unknown,
//! never as outside. All inputs are untrusted; nothing here panics and every
//! loop is bounded by the input length.

use std::cmp::Ordering;

use crate::model::Ecosystem;

mod order;
#[cfg(test)]
mod order_tests;
#[cfg(test)]
mod range_tests;

use order::{Kind, MAX_LEN, Num, Pep440, Semver, semver_number, semver_pre, without_build};
pub use order::{Scheme, TagRank, Version, order};

/// Most alternatives (`||`, `,`-unions) and clauses per range.
const MAX_ALTERNATIVES: usize = 16;

/// One end of an [`Interval`].
#[derive(Debug, Clone, PartialEq)]
pub struct Bound {
    /// The version.
    pub v: Version,
    /// Whether the bound itself is in the interval.
    pub inclusive: bool,
}

impl Bound {
    fn at(v: Version, inclusive: bool) -> Option<Bound> {
        Some(Bound { v, inclusive })
    }
}

/// A contiguous set of versions; `None` ends are unbounded.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Interval {
    /// Lower end.
    pub lo: Option<Bound>,
    /// Upper end.
    pub hi: Option<Bound>,
}

/// The order of two versions of which one may be a set: a PEP 440 version
/// without a local label stands for itself with any label (`==2.0.0` takes
/// `2.0.0+cu118`), so the labels count only where both have one. Maven has
/// two orders, and which it asks depends on the place: there is one here
/// where they agree.
fn loosely(a: &Version, b: &Version) -> Option<Ordering> {
    match (&a.0, &b.0) {
        (Kind::Pep440(x), Kind::Pep440(y)) if x.local.is_empty() || y.local.is_empty() => {
            Some(x.public_order(y))
        }
        _ => a.order_in_ranges(b),
    }
}

fn has_local(v: &Version) -> bool {
    matches!(&v.0, Kind::Pep440(p) if !p.local.is_empty())
}

/// Two intervals taken together.
enum Meet {
    Empty,
    Common(Box<Interval>),
    /// Two of the ends have no order.
    Unknown,
}

impl Interval {
    fn exact(v: Version) -> Interval {
        Interval {
            lo: Bound::at(v.clone(), true),
            hi: Bound::at(v, true),
        }
    }

    fn half_open(lo: Version, hi: Version) -> Interval {
        Interval {
            lo: Bound::at(lo, true),
            hi: Bound::at(hi, false),
        }
    }

    fn above(v: Version, inclusive: bool) -> Interval {
        Interval {
            lo: Bound::at(v, inclusive),
            hi: None,
        }
    }

    fn below(v: Version, inclusive: bool) -> Interval {
        Interval {
            lo: None,
            hi: Bound::at(v, inclusive),
        }
    }

    /// Whether `v` is inside; `None` when that cannot be told. A PyPI version
    /// without the local label that is asked for may still be the one that
    /// has it: a pin need not name the label of what it installs.
    pub fn contains(&self, v: &Version) -> Option<bool> {
        self.takes(v, false)
    }

    /// With `labelled`, a version without a local label has none.
    fn takes(&self, v: &Version, labelled: bool) -> Option<bool> {
        let end = |b: &Option<Bound>, inside: Ordering| match b {
            None => Some(true),
            Some(b) if labelled => Some(match is_wanted(&b.v, v)? {
                Ordering::Equal => b.inclusive,
                o => o == inside,
            }),
            Some(b) => match loosely(v, &b.v)? {
                Ordering::Equal if has_local(&b.v) && !has_local(v) => None,
                Ordering::Equal => Some(b.inclusive),
                o => Some(o == inside),
            },
        };
        match (
            end(&self.lo, Ordering::Greater),
            end(&self.hi, Ordering::Less),
        ) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        }
    }

    /// Whether `inner` is certainly a subset of `self`.
    fn covers(&self, inner: &Interval) -> bool {
        let end =
            |outer: &Option<Bound>, inner: &Option<Bound>, wider: Ordering| match (outer, inner) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(o), Some(i)) => {
                    // `==2.0.0` covers `==2.0.0+cu118`, not the other way round.
                    let order = if has_local(&o.v) {
                        o.v.order(&i.v)
                    } else {
                        loosely(&o.v, &i.v)
                    };
                    match order {
                        Some(Ordering::Equal) => o.inclusive || !i.inclusive,
                        Some(order) => order == wider,
                        None => false,
                    }
                }
            };
        end(&self.lo, &inner.lo, Ordering::Less) && end(&self.hi, &inner.hi, Ordering::Greater)
    }

    fn meet(&self, other: &Interval) -> Meet {
        /// The tighter of two ends; `Err` when they have no order.
        fn tighter(
            a: &Option<Bound>,
            b: &Option<Bound>,
            tight: Ordering,
        ) -> Result<Option<Bound>, ()> {
            let (Some(x), Some(y)) = (a, b) else {
                return Ok(a.clone().or_else(|| b.clone()));
            };
            Ok(Some(match loosely(&x.v, &y.v).ok_or(())? {
                // `<2` leaves out `2+cpu` too; `<=2` has it, and then what
                // names the label is tighter.
                Ordering::Equal if has_local(&x.v) != has_local(&y.v) => {
                    let (label, public) = if has_local(&x.v) { (x, y) } else { (y, x) };
                    if public.inclusive { label } else { public }.clone()
                }
                Ordering::Equal => Bound {
                    v: x.v.clone(),
                    inclusive: x.inclusive && y.inclusive,
                },
                o if o == tight => x.clone(),
                _ => y.clone(),
            }))
        }
        let (Ok(lo), Ok(hi)) = (
            tighter(&self.lo, &other.lo, Ordering::Greater),
            tighter(&self.hi, &other.hi, Ordering::Less),
        ) else {
            return Meet::Unknown;
        };
        if let (Some(l), Some(h)) = (&lo, &hi) {
            match loosely(&l.v, &h.v) {
                None => return Meet::Unknown,
                Some(Ordering::Greater) => return Meet::Empty,
                // Of a version without a label and one with it, the first
                // decides whether there is one between them.
                Some(Ordering::Equal) => {
                    let empty = match (has_local(&l.v), has_local(&h.v)) {
                        (false, true) => !l.inclusive,
                        (true, false) => !h.inclusive,
                        _ => !(l.inclusive && h.inclusive),
                    };
                    if empty {
                        return Meet::Empty;
                    }
                }
                Some(Ordering::Less) => {}
            }
        }
        Meet::Common(Box::new(Interval { lo, hi }))
    }
}

/// One alternative of a [`Range`].
#[derive(Debug, Clone, PartialEq, Default)]
struct Alternative {
    interval: Interval,
    /// npm and Cargo: the pre-releases its comparators name. A pre-release
    /// satisfies only an alternative that names one of the same three
    /// numbers.
    named: Vec<Version>,
    /// Cargo: where not even those are taken.
    releases_only: Vec<Interval>,
}

/// A bound that PEP 440 takes more out of than the order does.
#[derive(Debug, Clone, PartialEq)]
enum Edge {
    /// `<V`, `V` no pre-release: without the pre-releases of `V`.
    Below(Version),
    /// `>V`, `V` no post-release: without the post-releases of `V`.
    Above(Version),
}

impl Edge {
    /// Whether the edge takes out `v`, which the order leaves in.
    fn excludes(&self, v: &Version) -> bool {
        match self {
            Edge::Below(b) => pep(b).is_some_and(|b| {
                let first = with_dev0(b);
                pep(v).is_some_and(|v| {
                    v.public_order(&first) != Ordering::Less && v.public_order(b) == Ordering::Less
                })
            }),
            Edge::Above(b) => pep(b).zip(pep(v)).is_some_and(|(b, v)| v.is_post_of(b)),
        }
    }

    /// An interval with everything the edge takes out.
    fn zone(&self) -> Option<Interval> {
        match self {
            Edge::Below(v) => {
                let first = Version(Kind::Pep440(with_dev0(pep(v)?)));
                Some(Interval::half_open(first, v.clone()))
            }
            Edge::Above(v) => {
                let mut next = with_dev0(pep(v)?);
                next.post = None;
                match &mut next.pre {
                    Some((_, n)) => *n = n.next(),
                    None => next.release.push(Num::zero().next()),
                }
                Some(Interval {
                    lo: Bound::at(v.clone(), false),
                    hi: Bound::at(Version(Kind::Pep440(next)), false),
                })
            }
        }
    }
}

fn pep(v: &Version) -> Option<&Pep440> {
    match &v.0 {
        Kind::Pep440(p) => Some(p),
        _ => None,
    }
}

/// The first development release of a version: below all its pre-releases.
fn with_dev0(v: &Pep440) -> Pep440 {
    Pep440 {
        dev: Some(Num::zero()),
        local: Vec::new(),
        ..v.clone()
    }
}

/// A constraint: a union of intervals, and what the ecosystem adds to them.
#[derive(Debug, Clone, PartialEq)]
pub struct Range {
    alternatives: Vec<Alternative>,
    edges: Vec<Edge>,
    rule: Rule,
}

/// What a resolver asks of a version beside its place in the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rule {
    /// Nothing.
    Order,
    /// npm, Cargo: a pre-release must be asked for by name.
    NamedPrerelease,
    /// A Go `require` of a path without a major version in it: above 1, only
    /// `+incompatible` versions are of that path.
    SameGoPath,
}

impl Range {
    fn of(intervals: Vec<Interval>) -> Range {
        Range {
            alternatives: intervals
                .into_iter()
                .map(|interval| Alternative {
                    interval,
                    ..Alternative::default()
                })
                .collect(),
            edges: Vec::new(),
            rule: Rule::Order,
        }
    }

    /// Only `v`.
    pub fn exactly(v: Version) -> Range {
        Range::of(vec![Interval::exact(v)])
    }

    /// `v` and everything above it.
    pub fn at_least(v: Version) -> Range {
        Range::of(vec![Interval::above(v, true)])
    }

    /// Whether `v` lies in the range, by the order. `None`: that cannot be
    /// told, as the two have no order, or PEP 440's order and its rules for
    /// `<` and `>` disagree (`1.0rc1` and `<1.0`).
    pub fn place(&self, v: &Version) -> Option<bool> {
        let mut unsure = false;
        for a in &self.alternatives {
            match a.interval.contains(v) {
                Some(true) if self.edges.iter().any(|e| e.excludes(v)) => return None,
                Some(true) => return Some(true),
                Some(false) => {}
                None => unsure = true,
            }
        }
        (!unsure).then_some(false)
    }

    /// Whether the ecosystem's resolver takes `v` for the range, pre-releases
    /// that were asked for included. `None`: that cannot be told.
    pub fn admits(&self, v: &Version) -> Option<bool> {
        let mut unsure = false;
        for a in &self.alternatives {
            if !self.rule.allows(a, v) {
                continue;
            }
            match a.interval.takes(v, true) {
                Some(true) => return Some(!self.edges.iter().any(|e| e.excludes(v))),
                Some(false) => {}
                None => unsure = true,
            }
        }
        (!unsure).then_some(false)
    }

    /// Whether some version may satisfy both ranges: `false` only when that
    /// is certain not to be so.
    pub fn intersects(&self, other: &Range) -> bool {
        self.alternatives.iter().any(|a| {
            other
                .alternatives
                .iter()
                .any(|b| !matches!(a.interval.meet(&b.interval), Meet::Empty))
        })
    }

    /// Whether every version of `self` is certain to satisfy `other`. Each
    /// interval of `self` must sit inside one interval of `other`, so a union
    /// that only jointly covers an interval answers `false`.
    pub fn within(&self, other: &Range) -> bool {
        let covered = |a: &Alternative| {
            other
                .alternatives
                .iter()
                .any(|b| b.interval.covers(&a.interval))
        };
        // What an edge of `other` takes out must not be in `self`.
        let clear = |e: &Edge| {
            self.edges.contains(e)
                || e.zone().is_some_and(|zone| {
                    self.alternatives
                        .iter()
                        .all(|a| matches!(a.interval.meet(&zone), Meet::Empty))
                })
        };
        !self.alternatives.is_empty()
            && self.alternatives.iter().all(covered)
            && other.edges.iter().all(clear)
    }

    /// Whether `v`, which is not in the range, is older than all of it.
    fn is_older(&self, v: &Version) -> bool {
        self.alternatives.iter().all(|a| {
            a.interval.lo.as_ref().is_some_and(|b| {
                loosely(v, &b.v)
                    .is_some_and(|o| o == Ordering::Less || (o == Ordering::Equal && !b.inclusive))
            })
        })
    }

    /// Both constraints of a Python requirement at once; `None` when that is
    /// nothing, or unknown.
    fn and(self, other: Range) -> Option<Range> {
        let mut alternatives = Vec::new();
        for a in &self.alternatives {
            for b in &other.alternatives {
                match a.interval.meet(&b.interval) {
                    Meet::Empty => {}
                    Meet::Unknown => return None,
                    Meet::Common(interval) => alternatives.push(Alternative {
                        interval: *interval,
                        ..Alternative::default()
                    }),
                }
                if alternatives.len() > 2 * MAX_ALTERNATIVES {
                    return None;
                }
            }
        }
        let mut edges = self.edges;
        edges.extend(other.edges);
        (!alternatives.is_empty()).then_some(Range {
            alternatives,
            edges,
            rule: self.rule,
        })
    }
}

impl Alternative {
    /// Whether it is `*`, or what is the same.
    fn is_any(&self) -> bool {
        self.named.is_empty() && self.interval == Interval::default()
    }
}

impl Rule {
    fn allows(self, a: &Alternative, v: &Version) -> bool {
        let Kind::Semver(sv) = &v.0 else {
            return true;
        };
        match self {
            Rule::Order => true,
            Rule::NamedPrerelease => {
                let names = |n: &Version| matches!(&n.0, Kind::Semver(n) if n.core == sv.core);
                let releases = |i: &Interval| i.contains(v) == Some(true);
                sv.pre.is_empty()
                    || (a.named.iter().any(names) && !a.releases_only.iter().any(releases))
            }
            Rule::SameGoPath => sv.incompatible || !above_one(sv),
        }
    }
}

/// Whether the major version is above 1.
fn above_one(v: &Semver) -> bool {
    v.core[0] > Num::zero().next()
}

// ---------------------------------------------------------------------------
// Grammars
// ---------------------------------------------------------------------------

/// Parse a constraint as a manifest of `ecosystem` states it. `None` means
/// "not understood" (property references, dist-tags, git specs, a range that
/// nothing satisfies, ...).
pub fn parse_range(ecosystem: Ecosystem, raw: &str) -> Option<Range> {
    let s = raw.trim();
    if s.is_empty() || s.len() > MAX_LEN || !s.is_ascii() {
        return None;
    }
    match ecosystem {
        Ecosystem::Npm => semver_range(s, Scheme::Npm, false),
        Ecosystem::Cargo => semver_range(s, Scheme::Cargo, false),
        Ecosystem::Go => go_require(s),
        Ecosystem::Maven => maven_range(s, Scheme::Maven),
        Ecosystem::Nuget => nuget_range(s),
        Ecosystem::Pypi => python_range(s),
        Ecosystem::Bazel => Version::parse(ecosystem, s).map(Range::exactly),
        Ecosystem::GitSubmodule => None,
    }
}

/// Parse a range that a caller asks about: the ecosystem's own grammar, and
/// what advisories write. npm and Cargo take commas and blanks between
/// comparators (`>=1.0.0, <2.0.0`). Go, whose manifests have no ranges, has
/// npm's comparators over versions with or without `v` (`>=v0.38.0`,
/// `>=0.38.0 <0.40.0`). Maven and NuGet take any union of ranges.
pub fn parse_query_range(ecosystem: Ecosystem, raw: &str) -> Option<Range> {
    let s = raw.trim();
    let scheme = match ecosystem {
        Ecosystem::Npm => Scheme::Npm,
        Ecosystem::Cargo => Scheme::Cargo,
        Ecosystem::Go if s.starts_with(['<', '>', '=', '~', '^']) => Scheme::Go,
        Ecosystem::Maven | Ecosystem::Nuget if s.starts_with(['[', '(']) => {
            let scheme = Scheme::of(ecosystem)?;
            return (s.len() <= MAX_LEN)
                .then(|| bracket_ranges(s, scheme))
                .flatten();
        }
        _ => return parse_range(ecosystem, raw),
    };
    if s.is_empty() || s.len() > MAX_LEN || !s.is_ascii() {
        return None;
    }
    semver_range(s, scheme, true)
}

/// `1`, `1.2`, `1.x`, `1.2.3-rc.1`: the numbers before a wildcard or the end.
struct Partial {
    scheme: Scheme,
    nums: Vec<Num>,
    pre: Vec<String>,
    /// Whether it has a wildcard.
    wild: bool,
}

impl Partial {
    fn read(s: &str, scheme: Scheme, query: bool) -> Option<Partial> {
        let s = match scheme {
            Scheme::Cargo if !query => s,
            _ => s.strip_prefix('v').unwrap_or(s),
        };
        let (s, build) = without_build(s)?;
        let (core, pre) = match s.split_once('-') {
            Some((core, pre)) => (core, semver_pre(pre)?),
            None => (s, Vec::new()),
        };
        let mut nums = Vec::new();
        let mut wild = false;
        for (i, p) in core.split('.').enumerate() {
            if i > 2 {
                return None;
            }
            if matches!(p, "*" | "x" | "X") {
                // Cargo has `*` and `1.*.*`, and no `*.*`.
                if scheme == Scheme::Cargo && i > 0 && nums.is_empty() {
                    return None;
                }
                wild = true;
                continue;
            }
            let n = semver_number(scheme, p)?;
            // `1.x.2`: Cargo refuses it, and one npm takes it for `1.x` and
            // another for no range at all.
            if wild {
                return None;
            }
            nums.push(n);
        }
        let whole = nums.len() == 3;
        (whole || (pre.is_empty() && build.is_none())).then_some(Partial {
            scheme,
            nums,
            pre,
            wild,
        })
    }

    /// The version it names, zeros for what is missing.
    fn version(&self) -> Version {
        Version(Kind::Semver(Semver {
            npm: self.scheme == Scheme::Npm,
            ..Semver::new(self.nums.clone(), self.pre.clone())
        }))
    }

    /// The first release after all that share the numbers up to `i`; as an
    /// exclusive upper end, below its own pre-releases (`2.0.0-0`).
    fn next(&self, i: usize, prereleases: bool) -> Version {
        let mut nums: Vec<Num> = self.nums.iter().take(i + 1).cloned().collect();
        if let Some(n) = nums.last_mut() {
            *n = n.next();
        }
        lowest(nums, prereleases)
    }
}

/// `nums`, or the lowest pre-release of it.
fn lowest(nums: Vec<Num>, prerelease: bool) -> Version {
    let pre = if prerelease {
        vec!["0".to_string()]
    } else {
        Vec::new()
    };
    Version(Kind::Semver(Semver::new(nums, pre)))
}

/// npm's and Cargo's ranges.
fn semver_range(s: &str, scheme: Scheme, query: bool) -> Option<Range> {
    let mut alternatives: Vec<Alternative> = Vec::new();
    // Cargo has no `||`.
    let parts: Vec<&str> = if scheme == Scheme::Cargo {
        vec![s]
    } else {
        s.split("||").take(MAX_ALTERNATIVES + 1).collect()
    };
    if parts.len() > MAX_ALTERNATIVES {
        return None;
    }
    for part in parts {
        match semver_alternative(part.trim(), scheme, query)? {
            Some(a) => alternatives.push(a),
            // Nothing satisfies it.
            None => continue,
        }
    }
    // npm drops all others beside an alternative that takes any version, and
    // with them the pre-releases they name.
    if let Some(any) = alternatives.iter().position(Alternative::is_any) {
        alternatives = vec![alternatives.swap_remove(any)];
    }
    (!alternatives.is_empty()).then_some(Range {
        alternatives,
        edges: Vec::new(),
        rule: if scheme == Scheme::Go {
            Rule::Order
        } else {
            Rule::NamedPrerelease
        },
    })
}

/// One alternative; `Some(None)` when nothing satisfies it.
fn semver_alternative(s: &str, scheme: Scheme, query: bool) -> Option<Option<Alternative>> {
    let mut comparators: Vec<(&str, Partial)> = Vec::new();
    let hyphen = s
        .split_once(" - ")
        .filter(|_| scheme != Scheme::Cargo)
        .map(|(a, b)| (a.trim(), b.trim()));
    if let Some((a, b)) = hyphen {
        comparators.push((">=", Partial::read(a, scheme, query)?));
        comparators.push(("<=", Partial::read(b, scheme, query)?));
    } else {
        for (op, rest) in comparator_texts(s, scheme, query)? {
            comparators.push((op, Partial::read(rest, scheme, query)?));
        }
    }
    let named: Vec<Version> = comparators
        .iter()
        .filter(|(_, p)| !p.pre.is_empty())
        .map(|(_, p)| p.version())
        .collect();
    let cargo = scheme == Scheme::Cargo;
    // Cargo's `*` stands alone.
    if cargo && comparators.len() > 1 && comparators.iter().any(|(_, p)| p.nums.is_empty()) {
        return None;
    }
    let mut interval = Some(Interval::default());
    let mut releases_only = Vec::new();
    for (op, p) in &comparators {
        let mut part = semver_comparator(op, p, scheme, cargo && !named.is_empty())?;
        // `^9007199254740991.0.0` ends at a version that npm does not read,
        // and npm refuses the range.
        let readable = |b: &Option<Bound>| match b.as_ref().map(|b| &b.v.0) {
            Some(Kind::Semver(v)) => v.is_safe_for_npm(),
            _ => true,
        };
        if scheme == Scheme::Npm && !(readable(&part.lo) && readable(&part.hi)) {
            return None;
        }
        // npm drops `>=0.0.0`, also where it comes from `0.x` or `^0`: the
        // pre-releases of 0.0.0 are then not below it.
        let exact = p.nums.len() == 3 && matches!(*op, "" | "=");
        if scheme == Scheme::Npm && !exact && part.lo == Bound::at(lowest(Vec::new(), false), true)
        {
            part.lo = None;
        }
        // What nothing satisfies must still be read to its end.
        interval = match interval.as_ref().map(|i| i.meet(&part)) {
            Some(Meet::Common(i)) => Some(*i),
            Some(Meet::Unknown) => return None,
            Some(Meet::Empty) | None => None,
        };
        // What `1.2` names, Cargo takes for its releases, and only `^1.2`
        // for the pre-releases too.
        let releases = matches!(*op, "=" | "~" | ">=" | "<=") || (op.is_empty() && p.wild);
        if cargo && releases && (1..3).contains(&p.nums.len()) {
            let first = lowest(p.nums.clone(), true);
            releases_only.push(Interval::half_open(first, p.next(p.nums.len() - 1, true)));
        }
    }
    Some(interval.map(|interval| Alternative {
        interval,
        named,
        releases_only,
    }))
}

/// The comparators of an alternative as operator and operand. npm separates
/// them with blanks and Cargo with commas; both take blanks after the
/// operator.
fn comparator_texts(s: &str, scheme: Scheme, query: bool) -> Option<Vec<(&str, &str)>> {
    let mut out = Vec::new();
    let mut rest = s.trim();
    // An npm alternative without a comparator is any version.
    if rest.is_empty() {
        return (scheme == Scheme::Npm).then_some(out);
    }
    let commas = query || scheme == Scheme::Cargo;
    let blanks = query || scheme != Scheme::Cargo;
    loop {
        let (op, after) = split_op(rest);
        let after = after.trim_start();
        let end = after.find([' ', '\t', ',']).unwrap_or(after.len());
        let (operand, tail) = after.split_at(end);
        if operand.is_empty() || out.len() >= MAX_ALTERNATIVES {
            return None;
        }
        out.push((op, operand));
        rest = tail.trim_start();
        if rest.is_empty() {
            return Some(out);
        }
        match rest.strip_prefix(',') {
            Some(r) if commas => rest = r.trim_start(),
            None if blanks => {}
            _ => return None,
        }
    }
}

fn split_op(t: &str) -> (&str, &str) {
    t.split_at(t.find(|c| !"<>=~^!".contains(c)).unwrap_or(t.len()))
}

/// The versions one comparator takes. A partial version stands for all that
/// it names: `<=1` is `<2.0.0-0`, `>1.2` is `>=1.3.0`.
///
/// `lowered`: Cargo compares a pre-release that another comparator names with
/// the numbers alone of one that has fewer than three, so that `^1.2` starts
/// at `1.2.0-0` and `>1.2` at `1.3.0-0`.
fn semver_comparator(op: &str, p: &Partial, scheme: Scheme, lowered: bool) -> Option<Interval> {
    let cargo = scheme == Scheme::Cargo;
    let v = p.version();
    let n = p.nums.len();
    // The last number given; without any, every version is meant.
    let Some(last) = n.checked_sub(1) else {
        return match op {
            // npm takes that for a range that allows nothing.
            "<" | ">" if !cargo => Some(Interval::below(lowest(Vec::new(), true), false)),
            "" => Some(Interval::default()),
            "=" | ">=" | "<=" | "^" | "~" | "~>" if !cargo => Some(Interval::default()),
            _ => None,
        };
    };
    let whole = n == 3;
    let up_to = |i: usize| Some(Interval::half_open(v.clone(), p.next(i, true)));
    // The first number that is not zero, else the last one given.
    let caret = || p.nums.iter().position(|n| !n.is_zero()).unwrap_or(last);
    let from_first = |i: Option<Interval>| match i {
        Some(i) if lowered && !whole => Some(Interval {
            lo: Bound::at(lowest(p.nums.clone(), true), true),
            ..i
        }),
        i => i,
    };
    match op {
        // Cargo's `1.2` is `^1.2`, and its `1.2.*` is `=1.2`.
        "" if cargo && !p.wild => from_first(up_to(caret())),
        "^" => from_first(up_to(caret())),
        "~" => up_to(last.min(1)),
        "~>" if !cargo => up_to(last.min(1)),
        "" | "=" if whole => Some(Interval::exact(v)),
        "" | "=" => up_to(last),
        ">=" => Some(Interval::above(v, true)),
        ">" if whole => Some(Interval::above(v, false)),
        ">" => Some(Interval::above(p.next(last, lowered), true)),
        "<=" if whole => Some(Interval::below(v, true)),
        "<=" => Some(Interval::below(p.next(last, true), false)),
        "<" if whole => Some(Interval::below(v, false)),
        // A question about Go goes by the order alone: `<0.40` has
        // `0.40.0-rc.1`, as `<0.40.0` has.
        "<" => Some(Interval::below(
            lowest(p.nums.clone(), scheme != Scheme::Go),
            false,
        )),
        _ => None,
    }
}

/// A Go `require` is a minimum. A path without a major version in it has
/// v0, v1 and every `+incompatible` version; one with it has that major only.
fn go_require(s: &str) -> Option<Range> {
    let v = Version::read(Scheme::Go, s)?;
    let Kind::Semver(sv) = &v.0 else {
        return None;
    };
    if above_one(sv) && !sv.incompatible {
        let hi = lowest(vec![sv.core[0].next()], true);
        return Some(Range::of(vec![Interval::half_open(v, hi)]));
    }
    Some(Range {
        rule: Rule::SameGoPath,
        ..Range::at_least(v)
    })
}

/// Maven: `[1.0,2.0)`, `(,1.0]`, `[1.5]` and unions of these. A bare version
/// is what the build takes unless something else in it says otherwise.
fn maven_range(s: &str, scheme: Scheme) -> Option<Range> {
    if s.starts_with(['[', '(']) {
        let range = bracket_ranges(s, scheme)?;
        // Maven refuses parts that overlap or are out of order.
        let in_order = range.alternatives.windows(2).all(|w| match w {
            [a, b] => match (&a.interval.hi, &b.interval.lo) {
                (Some(hi), Some(lo)) => lo.v >= hi.v,
                (hi, _) => hi.is_none(),
            },
            _ => true,
        });
        return in_order.then_some(range);
    }
    Version::read(scheme, s).map(Range::exactly)
}

/// NuGet: one range in Maven's notation, a bare version as a minimum, or
/// `1.*`, which prefers 1.x and takes what is above when there is none.
fn nuget_range(s: &str) -> Option<Range> {
    if s.starts_with(['[', '(']) {
        let range = bracket_ranges(s, Scheme::Nuget)?;
        // It has no unions, and no `(,)`.
        let one = matches!(&range.alternatives[..], [a] if a.interval != Interval::default());
        return one.then_some(range);
    }
    let least = match s.strip_suffix('*') {
        None => s.to_string(),
        Some("") => "0".to_string(),
        Some(prefix) => {
            let prefix = prefix.strip_suffix('.')?;
            if prefix.contains(['-', '+']) {
                return None;
            }
            prefix.to_string()
        }
    };
    Version::read(Scheme::Nuget, &least).map(Range::at_least)
}

/// `[1.0,2.0)`, `(,1.0]`, `[1.5]`, and comma-joined unions.
fn bracket_ranges(s: &str, scheme: Scheme) -> Option<Range> {
    let mut out = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        if out.len() >= MAX_ALTERNATIVES {
            return None;
        }
        let from = match rest.as_bytes().first()? {
            b'[' => true,
            b'(' => false,
            _ => return None,
        };
        let close_at = rest.find([']', ')'])?;
        let to = rest.as_bytes().get(close_at) == Some(&b']');
        let body = rest.get(1..close_at)?;
        let end = |t: &str, inclusive: bool| -> Option<Option<Bound>> {
            if t.trim().is_empty() {
                return Some(None);
            }
            Some(Bound::at(Version::read(scheme, t)?, inclusive))
        };
        out.push(match body.split_once(',') {
            None if from && to => Interval::exact(Version::read(scheme, body)?),
            None => return None,
            Some((a, b)) => {
                let i = Interval {
                    lo: end(a, from)?,
                    hi: end(b, to)?,
                };
                // The wrong way round, or without an order.
                match Interval::default().meet(&i) {
                    Meet::Common(i) => *i,
                    _ => return None,
                }
            }
        });
        rest = rest.get(close_at + 1..)?.trim_start();
        if !rest.is_empty() {
            rest = rest.strip_prefix(',')?.trim_start();
            if rest.is_empty() {
                return None;
            }
        }
    }
    (!out.is_empty()).then(|| Range::of(out))
}

/// PEP 440 specifiers, and Poetry's `^1.2`, `~1.2` and `||`.
fn python_range(s: &str) -> Option<Range> {
    let mut all: Option<Range> = None;
    for (n, part) in s.split("||").enumerate() {
        if n >= MAX_ALTERNATIVES {
            return None;
        }
        let range = python_clauses(part)?;
        all = Some(match all {
            None => range,
            // The edges are of one alternative each: not told apart here.
            Some(a) if !a.edges.is_empty() || !range.edges.is_empty() => return None,
            Some(mut a) => {
                a.alternatives.extend(range.alternatives);
                a
            }
        });
    }
    all
}

/// Comma-separated clauses, all of which must hold.
fn python_clauses(s: &str) -> Option<Range> {
    let mut all = Range::of(vec![Interval::default()]);
    for (n, clause) in s.split(',').enumerate() {
        if n >= MAX_ALTERNATIVES {
            return None;
        }
        let clause = clause.trim();
        if !clause.is_empty() {
            all = all.and(python_clause(clause)?)?;
        }
    }
    Some(all)
}

fn python_clause(c: &str) -> Option<Range> {
    let (op, operand) = split_op(c);
    let operand = operand.trim();
    if op.is_empty() && operand == "*" {
        return Some(Range::of(vec![Interval::default()]));
    }
    let (operand, prefix) = match operand.strip_suffix(".*") {
        Some(o) => (o, true),
        None => (operand, false),
    };
    let v = Version::read(Scheme::Pypi, operand)?;
    let p = pep(&v)?.clone();
    let plain = p.pre.is_none() && p.post.is_none() && p.dev.is_none() && p.local.is_empty();
    if prefix && !plain {
        return None;
    }
    // `[lo, next)`, where next is the release with its number `i` one higher.
    let up_to = |lo: Pep440, i: usize| {
        let mut release: Vec<Num> = p.release.iter().take(i + 1).cloned().collect();
        if let Some(n) = release.last_mut() {
            *n = n.next();
        }
        let hi = with_dev0(&Pep440 {
            release,
            pre: None,
            post: None,
            ..p.clone()
        });
        Interval::half_open(Version(Kind::Pep440(lo)), Version(Kind::Pep440(hi)))
    };
    let last = p.release.len().checked_sub(1)?;
    let wanted = match (op, prefix) {
        ("==" | "!=" | "", true) => up_to(with_dev0(&p), last),
        ("==" | "!=" | "", false) => Interval::exact(v.clone()),
        // Only `==` and `!=` may name a local label.
        _ if !p.local.is_empty() => return None,
        ("~=", false) => up_to(p.clone(), last.checked_sub(1)?),
        ("~", _) => up_to(p.clone(), last.min(1)),
        ("^", _) => {
            let first = p.release.iter().position(|n| !n.is_zero());
            up_to(p.clone(), first.unwrap_or(last))
        }
        // `>=3.6.*` is no specifier any more; tools read it as `>=3.6`.
        (">=", _) => Interval::above(v.clone(), true),
        ("<=", _) => Interval::below(v.clone(), true),
        (">", _) => Interval::above(v.clone(), false),
        ("<", _) => Interval::below(v.clone(), false),
        // `===` compares texts, not versions.
        _ => return None,
    };
    let mut range = Range::of(if op == "!=" {
        // What is left on both sides.
        let flip = |b: &Option<Bound>| {
            b.clone().map(|b| Bound {
                inclusive: !b.inclusive,
                ..b
            })
        };
        vec![
            Interval {
                lo: None,
                hi: flip(&wanted.lo),
            },
            Interval {
                lo: flip(&wanted.hi),
                hi: None,
            },
        ]
    } else {
        vec![wanted]
    });
    match op {
        "<" if !p.is_prerelease() => range.edges.push(Edge::Below(v)),
        ">" if p.post.is_none() && p.dev.is_none() => range.edges.push(Edge::Above(v)),
        _ => {}
    }
    Some(range)
}

/// Between the ways that a version text can go where a condition of a Gradle
/// build decides: `1.4 | strictly=1.5`.
pub const WAYS: &str = " | ";

/// What a module of a Gradle build says of one package in one classpath, as
/// the texts of its declarations, constraints and forced versions.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Together {
    /// What holds in any case.
    pub all: Vec<String>,
    /// What may hold as well.
    pub maybe: Vec<String>,
}

impl Together {
    /// Nothing is known of what is said.
    pub fn unknown() -> Together {
        Together {
            all: Vec::new(),
            maybe: vec!["force=?".to_string()],
        }
    }

    /// Whether the build takes `published` beside all of this, in each way
    /// that its texts can go.
    fn compat(&self, published: &str) -> (Compat, Option<String>) {
        let mut ways: Vec<Vec<&str>> = vec![Vec::new()];
        for raw in &self.all {
            let mut longer = Vec::new();
            for way in &ways {
                for text in raw.split(WAYS) {
                    let mut way = way.clone();
                    if !way.contains(&text) {
                        way.push(text);
                    }
                    longer.push(way);
                }
            }
            if longer.len() > MAX_ALTERNATIVES {
                return (Compat::Unknown, None);
            }
            ways = longer;
        }
        let maybe: Vec<&str> = self.maybe.iter().flat_map(|m| m.split(WAYS)).collect();
        agreed(ways.iter().map(|all| beside(all, &maybe, published)))
    }
}

/// The verdict that all of them have, with the first note; else unknown.
fn agreed(
    verdicts: impl IntoIterator<Item = (Compat, Option<String>)>,
) -> (Compat, Option<String>) {
    let mut out: Option<(Compat, Option<String>)> = None;
    for (verdict, note) in verdicts {
        match &mut out {
            None => out = Some((verdict, note)),
            Some((first, _)) if *first != verdict => return (Compat::Unknown, None),
            Some((_, first)) if first.is_none() => *first = note,
            Some(_) => {}
        }
    }
    out.unwrap_or((Compat::Unknown, None))
}

/// Whether a Gradle build takes `published` where `all` is said of the package
/// and each of `maybe` may be. What is forced replaces all else. Without it
/// Gradle takes a version that every statement allows, and gives up one that a
/// single statement does not.
fn beside(all: &[&str], maybe: &[&str], published: &str) -> (Compat, Option<String>) {
    let forces = |raw: &&&str| raw.starts_with("force=");
    let is = |raw: &&str| compat_one(raw, published);
    if all
        .iter()
        .chain(maybe)
        .filter(forces)
        .any(|f| f.ends_with('?'))
    {
        return (Compat::Unknown, None);
    }
    let forced: Vec<_> = all.iter().filter(forces).map(is).collect();
    let may_be_forced = maybe.iter().filter(forces).map(is);
    if !forced.is_empty() {
        return agreed(forced.into_iter().chain(may_be_forced));
    }
    let unforced = unforced(&parts(all), &parts(maybe), published);
    agreed(std::iter::once(unforced).chain(may_be_forced))
}

/// The texts that force nothing. One that cannot be read is among them, and is
/// not comparable.
fn parts<'a>(texts: &[&'a str]) -> Vec<Part<'a>> {
    let kept = texts.iter().filter(|raw| !raw.starts_with("force="));
    kept.map(|raw| Part::read(raw)).collect()
}

fn unforced(all: &[Part<'_>], maybe: &[Part<'_>], published: &str) -> (Compat, Option<String>) {
    if let ([one], []) = (all, maybe) {
        return compat_one(one.raw, published);
    }
    let both = || all.iter().chain(maybe);
    // One that is rejected is never taken.
    let rejects = |p: &Part<'_>| p.reject.map_or(Some(false), |r| is_rejected(r, published));
    if let Some(p) = all.iter().find(|p| rejects(p) == Some(true)) {
        return (Compat::Outside, compat_one(p.raw, published).1);
    }
    let sure = both().all(|p| rejects(p) == Some(false));
    let judge = |p: &Part<'_>| {
        p.principal.map(|raw| {
            let (verdict, note) = compat_one(raw, published);
            if verdict == Compat::Outside && is_exceeded(raw, published) {
                (Compat::Unknown, None)
            } else {
                (verdict, note)
            }
        })
    };
    let (all_judged, maybe_judged): (Vec<_>, Vec<_>) = (
        all.iter().filter_map(judge).collect(),
        maybe.iter().filter_map(judge).collect(),
    );
    if let Some((_, note)) = all_judged.iter().find(|(v, _)| *v == Compat::Outside) {
        return (Compat::Outside, note.clone());
    }
    let mut judged = all_judged.iter().chain(&maybe_judged);
    if !sure || judged.any(|(v, _)| *v != Compat::Satisfies) {
        return (Compat::Unknown, None);
    }
    // Beside a strict range nothing from elsewhere counts: Gradle takes what
    // the module itself names in the range, else the preferred or the newest
    // version. A version below the range is no choice.
    let ranges: Vec<&Part<'_>> = both().filter(|p| p.is_strict_range()).collect();
    if !ranges.is_empty() {
        let inside = |name: &&str| {
            let mut of = ranges.iter().filter_map(|r| r.principal);
            of.all(|range| compat_one(range, name).0 != Compat::Outside)
        };
        let own: Vec<&str> = (all.iter().filter_map(Part::version))
            .filter(inside)
            .collect();
        if !own.contains(&published) {
            let mut open = maybe.iter().filter_map(Part::version).filter(inside);
            let certain = all.iter().any(Part::is_strict_range);
            if certain && !own.is_empty() && !open.any(|v| v == published) {
                let texts: Vec<&str> = both().map(|p| p.raw).take(MAX_ALTERNATIVES).collect();
                let note = format!(
                    "published@HEAD {published} is not the version that the build takes of {}",
                    texts.join(", ")
                );
                return (Compat::Outside, Some(note));
            }
            let newest = own.is_empty() && open.next().is_none();
            if !certain || !newest || both().any(|p| p.prefer.is_some()) {
                return (Compat::Unknown, None);
            }
        }
    }
    if all_judged.is_empty() && maybe_judged.is_empty() {
        // Only preferred versions, which give way to any other.
        return both()
            .next()
            .map_or((Compat::Satisfies, None), |p| compat_one(p.raw, published));
    }
    let note = all_judged.into_iter().chain(maybe_judged).next();
    (Compat::Satisfies, note.and_then(|(_, note)| note))
}

/// One version text of a Gradle build in its parts: what is required, what is
/// preferred and what is rejected.
#[derive(Debug, Clone, Copy)]
struct Part<'a> {
    raw: &'a str,
    /// `1.5`, `strictly=1.5`; or the whole text where it is not understood.
    principal: Option<&'a str>,
    prefer: Option<&'a str>,
    reject: Option<&'a str>,
}

impl<'a> Part<'a> {
    fn read(raw: &'a str) -> Part<'a> {
        let whole = Part {
            raw,
            principal: Some(raw),
            prefer: None,
            reject: None,
        };
        let mut out = Part {
            principal: None,
            ..whole
        };
        for part in raw.split(';') {
            let slot = match part.split_once('=') {
                Some(("prefer", v)) => {
                    out.prefer = Some(v);
                    continue;
                }
                Some(("reject", v)) => {
                    out.reject = Some(v);
                    continue;
                }
                // In a rich version `!!` is a part of the text.
                Some(("require", v)) if !v.ends_with("!!") => v,
                Some(("strictly" | "force", _)) | None => part,
                Some(_) => return whole,
            };
            if out.principal.replace(slot).is_some() {
                return whole;
            }
        }
        out
    }

    fn strict(&self) -> Option<&'a str> {
        let raw = self.principal?;
        raw.strip_prefix("strictly=").or(raw.strip_suffix("!!"))
    }

    fn is_strict_range(&self) -> bool {
        self.strict().is_some_and(|v| {
            v.starts_with(['[', '(', ']']) && one_version(v).is_none() && gradle_ends(v).is_some()
        })
    }

    /// The version it names, where it names one.
    fn version(&self) -> Option<&'a str> {
        match Takes::read(self.principal?)? {
            Takes::AtLeast(v) | Takes::Only(v) => Some(v),
            Takes::Between(_) => None,
        }
    }
}

/// Whether a version text of a Gradle build is a strict range.
pub(crate) fn is_strict_range(raw: &str) -> bool {
    Part::read(raw).is_strict_range()
}

/// Whether `1.6,1.7` rejects `published`. `None`: that is not known, as with
/// `1.+` and `?`.
fn is_rejected(list: &str, published: &str) -> Option<bool> {
    let published = published.trim();
    let mut known = Some(false);
    for one in list.split(',').map(str::trim) {
        if one == published || one == "+" {
            return Some(true);
        }
        let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_');
        let same = || {
            let read = |v| Version::read(Scheme::Gradle, v);
            Some(read(one)?.wins_over(&read(published)?)? == Ordering::Equal)
        };
        let is_one = !one.is_empty() && one.chars().all(plain) && !one.starts_with("latest.");
        if !is_one || same() != Some(false) {
            known = None;
        }
    }
    known
}

/// [`compat`] of a published version with all that a module of a Gradle build
/// says of its package, for each classpath that has it. Where they differ it
/// is unknown.
pub fn compat_together(ways: &[Together], published: Option<&str>) -> (Compat, Option<String>) {
    let Some(published) = published else {
        return (Compat::Unknown, None);
    };
    let verdicts: Vec<_> = ways.iter().map(|w| w.compat(published)).collect();
    // One that says why, if there is one.
    let first = (verdicts.iter().find(|(_, note)| note.is_some())).or(verdicts.first());
    let agreed = first
        .filter(|(v, _)| *v != Compat::Unknown && verdicts.iter().all(|(other, _)| other == v));
    match agreed.cloned() {
        Some(one) => one,
        None => {
            let texts: std::collections::BTreeSet<&str> = (ways.iter())
                .flat_map(|w| w.all.iter().chain(&w.maybe))
                .map(String::as_str)
                .collect();
            let texts: Vec<&str> = texts.into_iter().take(MAX_ALTERNATIVES).collect();
            let note = format!(
                "not certain with all that the build says of the package ({}); \
                 published@HEAD {published}",
                texts.join(", ")
            );
            (Compat::Unknown, Some(note))
        }
    }
}

/// Whether `published` is above a range that is not strict. Beside other
/// requirements Gradle takes such a version, and for the range alone not.
fn is_exceeded(raw: &str, published: &str) -> bool {
    let Some(Takes::Between(range)) =
        Takes::read(raw).filter(|_| gradle_ends(raw.trim()).is_some())
    else {
        return false;
    };
    let read = maven_range(range, Scheme::Gradle).zip(Version::read(Scheme::Gradle, published));
    read.is_none_or(|(range, v)| !range.is_older(&v))
}

/// [`compat`] of one version text of a Gradle build, in each way it can go.
fn compat_one(raw: &str, published: &str) -> (Compat, Option<String>) {
    compat(
        Ecosystem::Maven,
        Rules::Gradle,
        Some(raw),
        None,
        Some(published),
    )
}

/// Whose rules decide which version a build file's constraint installs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Rules {
    /// Those of the ecosystem.
    #[default]
    Ecosystem,
    /// Gradle's, for a `maven:` coordinate: every version it declares is a
    /// minimum, which a higher one may replace, and "higher" goes by an order
    /// of its own.
    Gradle,
    /// Those of a file that does not say which tool reads it: as Gradle's,
    /// which allow more than a `pom.xml` does. Nothing is said where Maven
    /// and Gradle read the same text differently.
    Either,
}

impl Rules {
    /// The rules for the constraints of a manifest.
    pub fn of(ecosystem: Ecosystem, manifest: &str) -> Rules {
        let name = manifest.rsplit('/').next().unwrap_or(manifest);
        if ecosystem != Ecosystem::Maven || name.ends_with(".xml") || name.ends_with(".pom") {
            Rules::Ecosystem
        } else if name.ends_with(".gradle") || name.ends_with(".gradle.kts") {
            Rules::Gradle
        } else {
            Rules::Either
        }
    }
}

/// A range that a caller asks about. Every answer is `Some(true)`: all that
/// may be installed lies in it, `Some(false)`: nothing of it does, or `None`:
/// that cannot be told.
///
/// The range is meant by the ecosystem's order. Under [`Rules::Gradle`] and
/// [`Rules::Either`] what may be installed goes by Gradle's: a version that is
/// installed needs both orders to agree on it, and of a minimum only its
/// leading numbers count ([`Floor`]).
#[derive(Debug, Clone)]
pub struct Asked {
    ecosystem: Ecosystem,
    range: Range,
    /// The same range by Gradle's order.
    gradle: Option<Range>,
}

/// What every version that Gradle may install for a minimum has in common:
/// its leading numbers, the ones with a `.` between them, are these or higher.
///
/// Of two versions Gradle takes the one with the higher base, which is the
/// part up to the first separator that is no `.`: `1.2.1.0.M1` over `1.2.1`,
/// and `2.1.0-alpha` over `2.1-1`. In a base a number is above any word, and
/// more numbers are above fewer. So whatever wins has leading numbers that
/// are at least those of the minimum, and with the same numbers and a zero
/// more it can be any pre-release of them. Maven compares the leading numbers
/// first too: a bound whose numbers are lower is below every such version,
/// and one with the same numbers is not, however many there are.
struct Floor(Vec<Num>);

impl Floor {
    /// The floor of a constraint of a Gradle build.
    fn of(raw: &str) -> Option<Floor> {
        let least = gradle_minimum(raw)?;
        // Both tools must be able to read it.
        Version::read(Scheme::Gradle, least)?;
        let mut numbers = Version::read(Scheme::Maven, least)?.leading_numbers();
        // An empty part is a zero to Maven, and to Gradle below any number: it
        // takes `2.0` over `2..5`.
        if let Some(empty) = least.split(['.', '-', '_', '+']).position(str::is_empty) {
            numbers.truncate(empty);
        }
        // A range takes any published version that is in it by the order of
        // all parts, where `1-7` is above `1.5`: only the first number holds.
        if raw.starts_with(['[', '(', ']']) && one_version(raw).is_none() {
            numbers.truncate(1);
        }
        Some(Floor(numbers))
    }

    /// Where everything from the floor on lies. There is always a higher
    /// version, so only an interval without an upper end has them all.
    fn place(&self, range: &Range) -> Option<bool> {
        let above =
            |end: &Option<Bound>| end.as_ref().is_some_and(|b| b.v.is_below_numbers(&self.0));
        let has_all = |i: &Interval| i.hi.is_none() && (i.lo.is_none() || above(&i.lo));
        if range.alternatives.iter().any(|a| has_all(&a.interval)) {
            Some(true)
        } else if range.alternatives.iter().all(|a| above(&a.interval.hi)) {
            Some(false)
        } else {
            None
        }
    }
}

/// Where all versions of `inner` lie against `outer`.
fn settled(inner: &Range, outer: &Range) -> Option<bool> {
    if inner.within(outer) {
        Some(true)
    } else if !inner.intersects(outer) {
        Some(false)
    } else {
        None
    }
}

impl Asked {
    /// Read a range as [`parse_query_range`] does.
    pub fn parse(ecosystem: Ecosystem, raw: &str) -> Option<Asked> {
        let range = parse_query_range(ecosystem, raw)?;
        let s = raw.trim();
        let gradle = if ecosystem != Ecosystem::Maven {
            None
        } else if s.starts_with(['[', '(']) {
            bracket_ranges(s, Scheme::Gradle)
        } else {
            Version::read(Scheme::Gradle, s).map(Range::exactly)
        };
        Some(Asked {
            ecosystem,
            range,
            gradle,
        })
    }

    /// Whether it is asked for a package of `ecosystem`.
    pub fn is_of(&self, ecosystem: Ecosystem) -> bool {
        self.ecosystem == ecosystem
    }

    /// Where one installed version lies.
    pub fn version(&self, rules: Rules, version: &str) -> Option<bool> {
        let place = self
            .range
            .place(&Version::parse(self.ecosystem, version)?)?;
        if rules == Rules::Ecosystem {
            return Some(place);
        }
        let by_gradle = self.gradle.as_ref()?;
        let same = by_gradle.place(&Version::read(Scheme::Gradle, version)?)?;
        (place == same).then_some(place)
    }

    /// Where `version` and all above it lie.
    pub fn at_least(&self, rules: Rules, version: &str) -> Option<bool> {
        if rules != Rules::Ecosystem {
            return Floor::of(version)?.place(&self.range);
        }
        let least = Version::parse(self.ecosystem, version)?;
        settled(&Range::at_least(least), &self.range)
    }

    /// Where all that a declared constraint allows lies. `>=1.5` is `1.5` and
    /// all above it in every ecosystem.
    pub fn constraint(&self, rules: Rules, raw: &str) -> Option<bool> {
        let raw = raw.trim();
        let least = raw.strip_prefix(">=").map(str::trim);
        match (rules, least) {
            (Rules::Gradle | Rules::Either, _) => self.at_least(rules, least.unwrap_or(raw)),
            (_, Some(v)) if Version::parse(self.ecosystem, v).is_some() => self.at_least(rules, v),
            _ => settled(&parse_range(self.ecosystem, raw)?, &self.range),
        }
    }

    /// Whether something that a declared constraint allows lies in the range.
    /// `None`: that cannot be told.
    pub fn meets(&self, rules: Rules, raw: &str) -> Option<bool> {
        if rules == Rules::Ecosystem {
            return Some(parse_range(self.ecosystem, raw)?.intersects(&self.range));
        }
        let raw = raw.trim();
        if Floor::of(raw)?.place(&self.range) == Some(false) {
            return Some(false);
        }
        let least = gradle_minimum(raw)?;
        let maven = Range::at_least(Version::read(Scheme::Maven, least)?);
        let gradle = Range::at_least(Version::read(Scheme::Gradle, least)?);
        let both = maven.intersects(&self.range) && gradle.intersects(self.gradle.as_ref()?);
        both.then_some(true)
    }
}

/// The ends of a range as Gradle reads it: one pair of brackets, `(` or `)` at
/// an end that is open for good, and one version only as `[1.5]`. Any other
/// text, a union too, is a version of that name to Gradle: `None`.
fn gradle_ends(raw: &str) -> Option<(&str, &str)> {
    let rest = raw.strip_prefix(['[', '(', ']'])?;
    let body = rest.strip_suffix([']', ')', '['])?;
    if body.contains(['[', '(', ']', ')']) {
        return None;
    }
    let Some((lo, hi)) = body.split_once(',') else {
        // `[1.5 ]` is no such range: Gradle allows a blank only before it.
        let one = body.trim_start();
        let closed = raw.starts_with('[') && raw.ends_with(']');
        let whole = !one.is_empty() && !one.contains(char::is_whitespace);
        return (closed && whole).then_some((one, one));
    };
    let (lo, hi) = (lo.trim(), hi.trim());
    let readable = (!lo.is_empty() || raw.starts_with('('))
        && (!hi.is_empty() || raw.ends_with(')'))
        && !(lo.is_empty() && hi.is_empty())
        && !hi.contains(',')
        && ![lo, hi].iter().any(|end| end.contains(char::is_whitespace));
    readable.then_some((lo, hi))
}

/// The version of `[1.5]` or `[1.5,1.5]`, which Gradle reads as `1.5`.
fn one_version(raw: &str) -> Option<&str> {
    let (lo, hi) = gradle_ends(raw)?;
    (lo == hi && raw.starts_with('[') && raw.ends_with(']')).then_some(lo)
}

/// The lowest version that a constraint of a Gradle build allows: `1.5` of
/// `1.5`, and of `[1.5,2.0)`, whose upper end another requirement can exceed.
fn gradle_minimum(raw: &str) -> Option<&str> {
    if !raw.starts_with(['[', '(', ']']) {
        return Some(raw);
    }
    let (least, _) = gradle_ends(raw)?;
    (!least.is_empty()).then_some(least)
}

/// What a declaration of a Gradle build takes when nothing else asks for the
/// module.
#[derive(Debug, Clone, Copy)]
enum Takes<'a> {
    /// `1.5` and `[1.5]`: a minimum.
    AtLeast(&'a str),
    /// `1.5!!` and `strictly=1.5`: that text and no other.
    Only(&'a str),
    /// A range is itself.
    Between(&'a str),
}

impl Takes<'_> {
    /// The parsers write a rich version as `key=value` parts. `None`: not
    /// understood, as is everything beside a `reject`.
    fn read(raw: &str) -> Option<Takes<'_>> {
        let mut only = None;
        for part in raw.split(';') {
            match part.split_once('=') {
                Some(("strictly" | "force", v)) => only = Some(v),
                Some(("prefer", _)) if only.is_some() => {}
                Some(_) => return None,
                None => {}
            }
        }
        let only = only.or_else(|| raw.strip_suffix("!!"));
        // A strict version is that text, blanks and all.
        let v = only.unwrap_or(raw.trim());
        let v = match one_version(v) {
            Some(one) => one,
            None if v.starts_with(['[', '(', ']']) => {
                return gradle_ends(v).map(|_| Takes::Between(v));
            }
            None => v,
        };
        Some(if only.is_some() {
            Takes::Only(v)
        } else {
            Takes::AtLeast(v)
        })
    }

    /// The same by the order of `scheme`.
    fn range(self, scheme: Scheme) -> Option<Range> {
        match self {
            Takes::AtLeast(v) => Version::read(scheme, v).map(Range::at_least),
            Takes::Only(v) => Version::read(scheme, v).map(Range::exactly),
            Takes::Between(v) => maven_range(v, scheme),
        }
    }

    /// Whether Gradle refuses `published` by a rule beside its order, whatever
    /// that order says of it: a snapshot for the release that is asked for,
    /// another text than the strict one, and what starts with the text of an
    /// open upper end, as `2.0-SNAPSHOT` for `[1.0,2.0)`.
    fn refuses(self, published: &str) -> bool {
        let published = published.trim();
        let Some(found) = Version::read(Scheme::Gradle, published) else {
            return false;
        };
        let read = |v| Version::read(Scheme::Gradle, v);
        match self {
            Takes::AtLeast(v) => read(v).is_some_and(|v| found.is_snapshot_of(&v)),
            Takes::Only(v) => read(v).is_some() && v != published,
            Takes::Between(range) => {
                let open = !range.ends_with(']');
                let end = gradle_ends(range).map(|(_, hi)| hi);
                end.is_some_and(|hi| open && read(hi).is_some() && published.starts_with(hi))
            }
        }
    }
}

/// Whether `found` is the version `wanted`. PyPI: the local label of the
/// found one counts only when the wanted one has a label, so `2.0.0+cu118`
/// is `2.0.0`. `None`: one of them cannot be read.
pub fn same_version(ecosystem: Ecosystem, wanted: &str, found: &str) -> Option<bool> {
    let wanted = Version::parse(ecosystem, wanted)?;
    let found = Version::parse(ecosystem, found)?;
    Some(is_wanted(&wanted, &found)? == Ordering::Equal)
}

/// The order of `found` against `wanted`, by the rule of [`same_version`].
pub(crate) fn is_wanted(wanted: &Version, found: &Version) -> Option<Ordering> {
    if has_local(wanted) {
        found.order(wanted)
    } else {
        loosely(found, wanted)
    }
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
/// version. Returns the verdict and a one-line note for agents. Under
/// [`Rules::Gradle`] a declared version is a minimum, and the orders of Maven
/// and Gradle must give the same, but for what Gradle refuses by another rule
/// than its order. Under [`Rules::Either`] that is unknown too, and so is a
/// range that Maven reads differently.
pub fn compat(
    ecosystem: Ecosystem,
    rules: Rules,
    constraint: Option<&str>,
    locked: Option<&str>,
    published: Option<&str>,
) -> (Compat, Option<String>) {
    let Some((published, scheme)) = published.zip(Scheme::of(ecosystem)) else {
        return (Compat::Unknown, None);
    };
    if let Some(c) = constraint.filter(|c| c.contains(WAYS) && locked.is_none()) {
        let mut ways = c.split(WAYS).map(|way| compat_one(way, published));
        let first = ways.next().filter(|_| rules == Rules::Gradle);
        return match first.filter(|(v, _)| ways.all(|(w, _)| w == *v)) {
            Some(one) if one.0 != Compat::Unknown => one,
            _ => (
                Compat::Unknown,
                Some(format!(
                    "declared {c}: a condition decides; published@HEAD {published}"
                )),
            ),
        };
    }
    if let Some(c) = constraint.filter(|_| rules == Rules::Gradle && locked.is_none()) {
        let part = Part::read(c.trim());
        if part.prefer.is_some() || part.reject.is_some() {
            return compat_rich(c, part, published);
        }
    }
    let by = |scheme| compat_by(ecosystem, scheme, rules, constraint, locked, published);
    let declared = constraint.map(str::trim).filter(|_| locked.is_none());
    if rules == Rules::Gradle {
        let takes = declared.and_then(Takes::read);
        if takes.is_some_and(|t| t.refuses(published)) {
            return by(Scheme::Gradle);
        }
    }
    let own = by(scheme);
    if rules == Rules::Ecosystem || own.0 == Compat::Unknown {
        return own;
    }
    // Which version of a range is forced goes by all that there are.
    let forced = declared.filter(|c| c.starts_with("force="));
    let several = matches!(forced.and_then(Takes::read), Some(Takes::Between(_)));
    if several && own.0 == Compat::Satisfies {
        let raw = declared.unwrap_or_default();
        let note = format!("declared {raw}: one of several; published@HEAD {published}");
        return (Compat::Unknown, Some(note));
    }
    let as_maven = || {
        let maven = Rules::Ecosystem;
        compat_by(ecosystem, scheme, maven, constraint, locked, published).0
    };
    // `[1.5]` is a minimum to Gradle.
    let in_brackets = declared.is_some_and(|c| c.starts_with('['));
    let one_reading = rules == Rules::Gradle || !in_brackets || own.0 == as_maven();
    if own == by(Scheme::Gradle) && one_reading {
        return own;
    }
    let (what, stated) = match (locked, constraint) {
        (Some(l), _) => ("locked", l),
        (None, c) => ("declared", c.unwrap_or_default()),
    };
    let note = format!(
        "{what} {stated} not comparable: Maven and Gradle order it and published@HEAD \
         {published} differently"
    );
    (Compat::Unknown, Some(note))
}

/// [`compat`] of a version of a Gradle build that prefers or rejects others.
fn compat_rich(raw: &str, part: Part<'_>, published: &str) -> (Compat, Option<String>) {
    let readable = |v| Version::read(Scheme::Gradle, v).is_some();
    let inside = |principal: &str, v| compat_one(principal, v).0;
    let verdict = match (part.principal, part.prefer) {
        (Some(p), Some(v)) if part.is_strict_range() => match inside(p, v) {
            // The range takes the preferred version, and one outside of it is
            // not looked at.
            Compat::Satisfies if v == published.trim() => Compat::Satisfies,
            Compat::Satisfies => Compat::Outside,
            Compat::Outside => inside(p, published),
            Compat::Unknown => Compat::Unknown,
        },
        (Some(p), _) => inside(p, published),
        // What is only preferred gives way to any other.
        (None, Some(v)) if readable(v) && readable(published) => Compat::Satisfies,
        (None, _) => Compat::Unknown,
    };
    let rejected = (part.reject).map_or(Some(false), |list| is_rejected(list, published));
    let verdict = match (verdict, rejected) {
        (Compat::Outside, _) | (_, Some(true)) => Compat::Outside,
        (Compat::Satisfies, None) => Compat::Unknown,
        (verdict, _) => verdict,
    };
    let what = match verdict {
        Compat::Satisfies => format!("declared {raw} admits published@HEAD {published}"),
        Compat::Outside => format!("published@HEAD {published} is not admitted by declared {raw}"),
        Compat::Unknown => format!("constraint {raw:?} not comparable; published@HEAD {published}"),
    };
    (verdict, Some(what))
}

fn compat_by(
    ecosystem: Ecosystem,
    scheme: Scheme,
    rules: Rules,
    constraint: Option<&str>,
    locked: Option<&str>,
    pub_raw: &str,
) -> (Compat, Option<String>) {
    let Some(pv) = Version::read(scheme, pub_raw) else {
        return (
            Compat::Unknown,
            Some(format!("published@HEAD {pub_raw:?} is not a plain version")),
        );
    };
    if let Some(l) = locked {
        // A lock decides: one that cannot be compared leaves nothing to say.
        // To Gradle `2.01` is another version than `2.1`, and neither is higher.
        let named = scheme != Scheme::Gradle || l.trim() == pub_raw.trim();
        let order = Version::read(scheme, l)
            .and_then(|lv| is_wanted(&pv, &lv))
            .filter(|order| named || *order != Ordering::Equal);
        let rel = match order.map(Ordering::reverse) {
            None => {
                return (
                    Compat::Unknown,
                    Some(format!(
                        "locked {l} not comparable; published@HEAD {pub_raw}"
                    )),
                );
            }
            Some(Ordering::Equal) => {
                return (
                    Compat::Satisfies,
                    Some(format!("locked {l} = published@HEAD {pub_raw}")),
                );
            }
            Some(Ordering::Greater) => "newer than",
            Some(Ordering::Less) => "older than",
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
    let takes = (rules != Rules::Ecosystem)
        .then(|| Takes::read(c.trim()))
        .flatten();
    let range = match rules {
        Rules::Gradle | Rules::Either => takes.and_then(|t| t.range(scheme)),
        Rules::Ecosystem => parse_range(ecosystem, c),
    };
    let Some(range) = range else {
        return (
            Compat::Unknown,
            Some(format!(
                "constraint {c:?} not comparable; published@HEAD {pub_raw}"
            )),
        );
    };
    // Which of two versions wins is not all in their order.
    let admitted = match takes.filter(|_| scheme == Scheme::Gradle) {
        Some(t) if t.refuses(pub_raw) => Some(false),
        Some(Takes::AtLeast(v)) => Version::read(scheme, v)
            .and_then(|least| pv.wins_over(&least))
            .map(|order| order != Ordering::Less),
        _ => range.admits(&pv),
    };
    match admitted {
        None => (
            Compat::Unknown,
            Some(format!(
                "constraint {c:?} not comparable; published@HEAD {pub_raw}"
            )),
        ),
        Some(true) => (
            Compat::Satisfies,
            Some(format!("declared {c} admits published@HEAD {pub_raw}")),
        ),
        Some(false) => {
            let pre = if Version::parse(ecosystem, pub_raw).is_some_and(|v| v.is_prerelease()) {
                " (a pre-release/snapshot)"
            } else {
                ""
            };
            let side = if range.place(&pv) == Some(true) {
                // In between, and still not taken: a pre-release that the
                // constraint does not name.
                "not admitted by"
            } else if range.is_older(&pv) {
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
