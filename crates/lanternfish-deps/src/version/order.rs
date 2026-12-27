//! Versions and their order, one rule per ecosystem.
//!
//! Each ecosystem has its own grammar and its own order, and here each has
//! its own code, written after the implementation the ecosystem runs:
//!
//! | [`Scheme`] | rule | written after |
//! |---|---|---|
//! | `Npm` | SemVer 2.0, item 11 | node-semver, strict |
//! | `Cargo` | SemVer 2.0, item 11 | the `semver` crate (`cmp_precedence`) |
//! | `Go` | SemVer 2.0, item 11, `v1` and `v1.2` allowed | `golang.org/x/mod/semver` |
//! | `Pypi` | PEP 440 | `packaging` |
//! | `Maven` | `ComparableVersion`; in ranges also `GenericVersion` | Maven 3.9 |
//! | `Gradle` | `StaticVersionComparator` | Gradle 8 |
//! | `Nuget` | four numbers, labels without case | `NuGet.Versioning` |
//! | `Bazel` | Bzlmod's version format | Bazel's documentation |
//!
//! A text that the grammar does not read is no [`Version`], and two versions
//! that a rule does not order have no order: the answer is `None`, which
//! callers report as "cannot tell". Nothing is approximated, no part is
//! dropped and no number is cut: numbers are kept as digits. All inputs are
//! untrusted; nothing here panics, and the length of a text bounds all work.
//!
//! These orders are partial: sort nothing by them. [`TagRank`] is total, for
//! names that only have to be ranked.

use std::cmp::Ordering;

use crate::model::Ecosystem;

/// Longest version we look at (node-semver's limit too).
pub(super) const MAX_LEN: usize = 256;

/// Whose rules a version is read and ordered by.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scheme {
    /// npm.
    Npm,
    /// Cargo.
    Cargo,
    /// Go modules.
    Go,
    /// PyPI (PEP 440).
    Pypi,
    /// Maven.
    Maven,
    /// Gradle's conflict resolution, which orders the versions of a Maven
    /// repository by a rule of its own.
    Gradle,
    /// NuGet.
    Nuget,
    /// Bazel modules.
    Bazel,
}

impl Scheme {
    /// The rule of an ecosystem; a git submodule has no versions.
    pub fn of(ecosystem: Ecosystem) -> Option<Scheme> {
        Some(match ecosystem {
            Ecosystem::Npm => Scheme::Npm,
            Ecosystem::Cargo => Scheme::Cargo,
            Ecosystem::Go => Scheme::Go,
            Ecosystem::Pypi => Scheme::Pypi,
            Ecosystem::Maven => Scheme::Maven,
            Ecosystem::Nuget => Scheme::Nuget,
            Ecosystem::Bazel => Scheme::Bazel,
            Ecosystem::GitSubmodule => return None,
        })
    }
}

/// The order of two versions under a scheme. `None`: one of them cannot be
/// read, or the rule contradicts itself on them.
pub fn order(scheme: Scheme, a: &str, b: &str) -> Option<Ordering> {
    Version::read(scheme, a)?.order(&Version::read(scheme, b)?)
}

/// A number of any length: its digits, without leading zeros.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Num(String);

impl Num {
    pub(super) fn zero() -> Num {
        Num(String::new())
    }

    /// Digits only, at least one.
    pub(super) fn read(s: &str) -> Option<Num> {
        is_digits(s).then(|| Num(s.trim_start_matches('0').to_string()))
    }

    pub(super) fn is_zero(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn next(&self) -> Num {
        let mut digits = self.0.clone().into_bytes();
        for d in digits.iter_mut().rev() {
            if *d == b'9' {
                *d = b'0';
            } else {
                *d += 1;
                return Num(digits.iter().map(|b| char::from(*b)).collect());
            }
        }
        Num(std::iter::once('1')
            .chain(digits.iter().map(|b| char::from(*b)))
            .collect())
    }

    fn at_most(&self, max: &str) -> bool {
        (self.0.len(), self.0.as_str()) <= (max.len(), max)
    }
}

impl Ord for Num {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .len()
            .cmp(&other.0.len())
            .then_with(|| self.0.cmp(&other.0))
    }
}

impl PartialOrd for Num {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn is_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Numbers compared one by one, a missing one as zero.
fn padded(a: &[Num], b: &[Num]) -> Ordering {
    let zero = Num::zero();
    for i in 0..a.len().max(b.len()) {
        let o = a.get(i).unwrap_or(&zero).cmp(b.get(i).unwrap_or(&zero));
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

/// A version, read by one scheme. `==`, `<` and so on follow
/// [`Version::order`]: where that is `None`, all of them are false.
#[derive(Debug, Clone)]
pub struct Version(pub(super) Kind);

#[derive(Debug, Clone)]
pub(super) enum Kind {
    Semver(Semver),
    Pep440(Pep440),
    Maven(Maven),
    Gradle(Gradle),
    Nuget(Nuget),
    Bazel(Bazel),
}

impl Version {
    /// Read `raw` as a version of `ecosystem`.
    pub fn parse(ecosystem: Ecosystem, raw: &str) -> Option<Version> {
        Version::read(Scheme::of(ecosystem)?, raw)
    }

    /// Read `raw` by the rules of `scheme`.
    pub fn read(scheme: Scheme, raw: &str) -> Option<Version> {
        let s = raw.trim();
        if s.is_empty() || s.len() > MAX_LEN || !s.is_ascii() {
            return None;
        }
        Some(Version(match scheme {
            Scheme::Npm | Scheme::Cargo | Scheme::Go => Kind::Semver(Semver::read(scheme, s)?),
            Scheme::Pypi => Kind::Pep440(Pep440::read(s)?),
            Scheme::Maven => Kind::Maven(Maven::read(s)?),
            Scheme::Gradle => Kind::Gradle(read_gradle(s)?),
            Scheme::Nuget => Kind::Nuget(Nuget::read(s)?),
            Scheme::Bazel => Kind::Bazel(Bazel::read(s)?),
        }))
    }

    /// The order of two versions. `None`: they were read by the rules of two
    /// ecosystems, or the rule contradicts itself on them.
    pub fn order(&self, other: &Version) -> Option<Ordering> {
        match (&self.0, &other.0) {
            (Kind::Semver(a), Kind::Semver(b)) => a.order(b),
            (Kind::Pep440(a), Kind::Pep440(b)) => Some(a.order(b)),
            (Kind::Maven(a), Kind::Maven(b)) => maven_order(&a.items, &b.items),
            (Kind::Gradle(a), Kind::Gradle(b)) => gradle_order(&a.parts, &b.parts),
            (Kind::Nuget(a), Kind::Nuget(b)) => Some(a.order(b)),
            (Kind::Bazel(a), Kind::Bazel(b)) => Some(a.order(b)),
            _ => None,
        }
    }

    /// The order of two versions as the ends of a range need it: Maven's
    /// resolver judges ranges by an order of its own, and `None` is also said
    /// where that one differs.
    pub(super) fn order_in_ranges(&self, other: &Version) -> Option<Ordering> {
        let order = self.order(other)?;
        match (&self.0, &other.0) {
            (Kind::Maven(a), Kind::Maven(b)) => {
                (order == tokens_order(&a.tokens, &b.tokens)).then_some(order)
            }
            _ => Some(order),
        }
    }

    /// Which of two versions wins where both are asked for: [`Self::order`],
    /// but for Gradle, which compares their bases first and calls `1.2.3`
    /// higher than `1.2-4`. Of a release and a snapshot with the same base,
    /// `1.5` and `1.5-1-SNAPSHOT`, it keeps the release; `1.5-20240101.123456-7`
    /// is a snapshot too. `None` also where it asks for the status of the
    /// module, which `1.5-1SNAPSHOT` changes, and where it keeps the one that
    /// it meets first: `1.5` and `1.05`.
    pub fn wins_over(&self, other: &Version) -> Option<Ordering> {
        let (Kind::Gradle(a), Kind::Gradle(b)) = (&self.0, &other.0) else {
            return self.order(other);
        };
        let bases = gradle_order(a.base(), b.base())?;
        if bases != Ordering::Equal {
            return Some(bases);
        }
        if !a.has_base_of(b) {
            return None;
        }
        if a.is_snapshot_of(b) {
            return Some(Ordering::Less);
        }
        if b.is_snapshot_of(a) {
            return Some(Ordering::Greater);
        }
        let order = gradle_order(&a.parts, &b.parts)?;
        if order == Ordering::Equal && a.text != b.text {
            return None;
        }
        let (higher, lower) = if order == Ordering::Less {
            (b, a)
        } else {
            (a, b)
        };
        let by_status = higher.is_snapshot() && !higher.is_maven_snapshot() && !lower.is_snapshot();
        (order == Ordering::Equal || !by_status).then_some(order)
    }

    /// Whether this is a snapshot that Gradle gives up for the release `v`.
    pub(super) fn is_snapshot_of(&self, v: &Version) -> bool {
        matches!((&self.0, &v.0), (Kind::Gradle(a), Kind::Gradle(b)) if a.is_snapshot_of(b))
    }

    /// The numbers a Maven version starts with, the ones that a `.` parts.
    pub(super) fn leading_numbers(&self) -> Vec<Num> {
        let Kind::Maven(v) = &self.0 else {
            return Vec::new();
        };
        let number = |i: &Item| match i {
            Item::Num(n) => Some(n.clone()),
            _ => None,
        };
        v.items.iter().map_while(number).collect()
    }

    /// Whether a Maven version is below every one whose leading numbers are
    /// `floor` or higher, by both rules of Maven: `1.0-5` starts with `1.0`
    /// for the one and with `1.0.5` for the other.
    pub(super) fn is_below_numbers(&self, floor: &[Num]) -> bool {
        let Kind::Maven(v) = &self.0 else {
            return false;
        };
        let number = |t: &Token| match t {
            Token::Num(n) => Some(n.clone()),
            _ => None,
        };
        let tokens: Vec<Num> = v.tokens.iter().map_while(number).collect();
        let below = |numbers: &[Num]| padded(numbers, floor) == Ordering::Less;
        below(&self.leading_numbers()) && below(&tokens)
    }

    /// Whether this is a pre-release (`-rc1`, `-SNAPSHOT`, `.dev1`, ...).
    pub fn is_prerelease(&self) -> bool {
        match &self.0 {
            Kind::Semver(v) => !v.pre.is_empty(),
            Kind::Pep440(v) => v.is_prerelease(),
            // Below what it would be without its qualifiers.
            Kind::Maven(Maven { items: v, .. }) => {
                let numbers = v.iter().take_while(|i| matches!(i, Item::Num(_))).count();
                sign(v.get(numbers..).unwrap_or_default()) == Ordering::Less
            }
            Kind::Gradle(v) => v.parts.iter().any(|p| !is_digits(p)),
            Kind::Nuget(v) => !v.labels.is_empty(),
            Kind::Bazel(v) => !v.pre.is_empty(),
        }
    }
}

impl PartialEq for Version {
    fn eq(&self, other: &Self) -> bool {
        self.order(other) == Some(Ordering::Equal)
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        self.order(other)
    }
}

// ---------------------------------------------------------------------------
// SemVer: npm, Cargo, Go
// ---------------------------------------------------------------------------

/// `major.minor.patch[-pre]`. The build metadata has no part in the order.
#[derive(Debug, Clone)]
pub(super) struct Semver {
    pub(super) core: [Num; 3],
    pub(super) pre: Vec<String>,
    /// Go's `+incompatible`: a major version above 1 on a path without it.
    pub(super) incompatible: bool,
    /// npm: numbers in the pre-release are compared as JavaScript does.
    pub(super) npm: bool,
}

/// `Number.MAX_SAFE_INTEGER`.
const NPM_MAX: &str = "9007199254740991";

/// The largest number a scheme takes.
fn semver_max(scheme: Scheme) -> Option<&'static str> {
    match scheme {
        Scheme::Npm => Some(NPM_MAX),
        Scheme::Cargo => Some("18446744073709551615"),
        _ => None,
    }
}

/// One of `major.minor.patch`: no leading zero, within the scheme's limit.
pub(super) fn semver_number(scheme: Scheme, s: &str) -> Option<Num> {
    if s.len() > 1 && s.starts_with('0') {
        return None;
    }
    Num::read(s).filter(|n| semver_max(scheme).is_none_or(|max| n.at_most(max)))
}

/// The dot-separated identifiers after `-`.
pub(super) fn semver_pre(s: &str) -> Option<Vec<String>> {
    s.split('.')
        .map(|id| {
            let ok = is_identifier(id) && !(id.len() > 1 && id.starts_with('0') && is_digits(id));
            ok.then(|| id.to_string())
        })
        .collect()
}

fn is_identifier(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// `s` without its build metadata, which must be well formed.
pub(super) fn without_build(s: &str) -> Option<(&str, Option<&str>)> {
    match s.split_once('+') {
        None => Some((s, None)),
        Some((rest, build)) => build
            .split('.')
            .all(is_identifier)
            .then_some((rest, Some(build))),
    }
}

impl Semver {
    pub(super) fn new(mut nums: Vec<Num>, pre: Vec<String>) -> Semver {
        let mut nums = nums.drain(..);
        let mut next = || nums.next().unwrap_or_else(Num::zero);
        Semver {
            core: [next(), next(), next()],
            pre,
            incompatible: false,
            npm: false,
        }
    }

    fn read(scheme: Scheme, s: &str) -> Option<Semver> {
        // Go writes `v`, node-semver allows it, Cargo does not.
        let s = match scheme {
            Scheme::Cargo => s,
            _ => s.strip_prefix('v').unwrap_or(s),
        };
        let (s, build) = without_build(s)?;
        let (core, pre) = match s.split_once('-') {
            Some((core, pre)) => (core, semver_pre(pre)?),
            None => (s, Vec::new()),
        };
        let nums = core
            .split('.')
            .take(4)
            .map(|n| semver_number(scheme, n))
            .collect::<Option<Vec<_>>>()?;
        let short = scheme == Scheme::Go && nums.len() < 3 && pre.is_empty() && build.is_none();
        if nums.len() != 3 && !short {
            return None;
        }
        Some(Semver {
            incompatible: build == Some("incompatible"),
            npm: scheme == Scheme::Npm,
            ..Semver::new(nums, pre)
        })
    }

    /// Whether every number is one that npm reads.
    pub(super) fn is_safe_for_npm(&self) -> bool {
        self.core.iter().all(|n| n.at_most(NPM_MAX))
    }

    /// `None`: npm takes two numbers of the pre-release for one.
    pub(super) fn order(&self, other: &Semver) -> Option<Ordering> {
        let order = self
            .core
            .cmp(&other.core)
            .then_with(|| semver_pre_order(&self.pre, &other.pre));
        let same_double = |(x, y): (&String, &String)| {
            is_digits(x) && is_digits(y) && x.parse::<f64>().ok() == y.parse::<f64>().ok()
        };
        let differs = self.pre.iter().zip(&other.pre).find(|(x, y)| x != y);
        let unsure =
            (self.npm || other.npm) && self.core == other.core && differs.is_some_and(same_double);
        (!unsure).then_some(order)
    }
}

/// SemVer 2.0, item 11: none is above any; numbers are below texts; texts
/// compare as ASCII; the start of a longer list is below it.
fn semver_pre_order(a: &[String], b: &[String]) -> Ordering {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater,
        (false, true) => return Ordering::Less,
        (false, false) => {}
    }
    identifiers_order(a, b)
}

fn identifiers_order(a: &[String], b: &[String]) -> Ordering {
    for (x, y) in a.iter().zip(b) {
        let o = match (Num::read(x), Num::read(y)) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => x.cmp(y),
        };
        if o != Ordering::Equal {
            return o;
        }
    }
    a.len().cmp(&b.len())
}

// ---------------------------------------------------------------------------
// PEP 440
// ---------------------------------------------------------------------------

/// `[epoch!]release[pre][post][dev][+local]`.
#[derive(Debug, Clone)]
pub(super) struct Pep440 {
    pub(super) epoch: Num,
    pub(super) release: Vec<Num>,
    /// 0 = a, 1 = b, 2 = rc.
    pub(super) pre: Option<(u8, Num)>,
    pub(super) post: Option<Num>,
    pub(super) dev: Option<Num>,
    pub(super) local: Vec<Local>,
}

/// A part of a local label: a number is above any text.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Local {
    Text(String),
    Num(Num),
}

/// The first of the names that `s` starts with, after an optional separator,
/// and what follows it.
fn pep_name<'a, T: Copy>(s: &'a str, names: &[(&str, T)]) -> Option<(T, &'a str)> {
    let t = s.strip_prefix(['-', '_', '.']).unwrap_or(s);
    names
        .iter()
        .find_map(|(name, value)| Some((*value, t.strip_prefix(name)?)))
}

/// `[-_.]?[0-9]*` after a name; a missing number is 0. What comes next may
/// have a separator of its own, and needs none.
fn pep_number(s: &str) -> (Num, &str) {
    let t = s.strip_prefix(['-', '_', '.']).unwrap_or(s);
    let (digits, rest) = t.split_at(t.bytes().take_while(u8::is_ascii_digit).count());
    match Num::read(digits) {
        Some(n) => (n, rest),
        None => (Num::zero(), t),
    }
}

impl Pep440 {
    fn read(s: &str) -> Option<Pep440> {
        let lower = s.to_ascii_lowercase();
        let s = lower.strip_prefix('v').unwrap_or(&lower);
        let (s, local) = match s.split_once('+') {
            None => (s, Vec::new()),
            Some((s, local)) => (s, Self::read_local(local)?),
        };
        let (epoch, mut s) = match s.split_once('!') {
            None => (Num::zero(), s),
            Some((epoch, s)) => (Num::read(epoch)?, s),
        };
        let mut release = Vec::new();
        loop {
            let (digits, rest) = s.split_at(s.bytes().take_while(u8::is_ascii_digit).count());
            release.push(Num::read(digits)?);
            s = rest;
            match rest.strip_prefix('.') {
                Some(r) if r.starts_with(|c: char| c.is_ascii_digit()) => s = r,
                _ => break,
            }
        }
        let mut v = Pep440 {
            epoch,
            release,
            pre: None,
            post: None,
            dev: None,
            local,
        };
        // Longer names first: `alpha` also starts with `a`.
        const PRE: [(&str, u8); 8] = [
            ("alpha", 0),
            ("a", 0),
            ("beta", 1),
            ("b", 1),
            ("preview", 2),
            ("pre", 2),
            ("rc", 2),
            ("c", 2),
        ];
        if let Some((kind, rest)) = pep_name(s, &PRE) {
            let (n, rest) = pep_number(rest);
            v.pre = Some((kind, n));
            s = rest;
        }
        // `1.0-1` is `1.0.post1`.
        let implicit = s
            .strip_prefix('-')
            .map(|r| r.split_at(r.bytes().take_while(u8::is_ascii_digit).count()))
            .and_then(|(digits, rest)| Some((Num::read(digits)?, rest)));
        if let Some((n, rest)) = implicit {
            v.post = Some(n);
            s = rest;
        } else if let Some(((), rest)) = pep_name(s, &[("post", ()), ("rev", ()), ("r", ())]) {
            let (n, rest) = pep_number(rest);
            v.post = Some(n);
            s = rest;
        }
        if let Some(((), rest)) = pep_name(s, &[("dev", ())]) {
            let (n, rest) = pep_number(rest);
            v.dev = Some(n);
            s = rest;
        }
        s.is_empty().then_some(v)
    }

    fn read_local(s: &str) -> Option<Vec<Local>> {
        s.split(['-', '_', '.'])
            .map(|p| match Num::read(p) {
                Some(n) => Some(Local::Num(n)),
                None => (!p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric()))
                    .then(|| Local::Text(p.to_string())),
            })
            .collect()
    }

    pub(super) fn is_prerelease(&self) -> bool {
        self.pre.is_some() || self.dev.is_some()
    }

    /// The order without the local labels.
    pub(super) fn public_order(&self, other: &Pep440) -> Ordering {
        // A development release of the release itself is below its
        // pre-releases; without either, a version is above them.
        type Pre<'a> = (u8, Option<&'a (u8, Num)>);
        fn pre(v: &Pep440) -> Pre<'_> {
            match &v.pre {
                Some(p) => (1, Some(p)),
                None if v.post.is_none() && v.dev.is_some() => (0, None),
                None => (2, None),
            }
        }
        fn dev(v: &Pep440) -> (bool, Option<&Num>) {
            (v.dev.is_none(), v.dev.as_ref())
        }
        self.epoch
            .cmp(&other.epoch)
            .then_with(|| padded(&self.release, &other.release))
            .then_with(|| pre(self).cmp(&pre(other)))
            .then_with(|| self.post.cmp(&other.post))
            .then_with(|| dev(self).cmp(&dev(other)))
    }

    pub(super) fn order(&self, other: &Pep440) -> Ordering {
        self.public_order(other)
            .then_with(|| self.local.cmp(&other.local))
    }

    /// Whether this is a post-release of `v` (`1.0a1.post2` of `1.0a1`).
    pub(super) fn is_post_of(&self, v: &Pep440) -> bool {
        self.post.is_some()
            && self.epoch == v.epoch
            && padded(&self.release, &v.release) == Ordering::Equal
            && self.pre == v.pre
    }
}

// ---------------------------------------------------------------------------
// Maven
// ---------------------------------------------------------------------------

/// A version as the two rules of Maven read it. `ComparableVersion` is the
/// documented one, and the version's order. `GenericVersion` of Maven's
/// resolver decides which version a range takes. They differ on versions such
/// as `3.SP-1`: see [`Version::order_in_ranges`].
#[derive(Debug, Clone)]
pub(super) struct Maven {
    items: Vec<Item>,
    tokens: Vec<Token>,
}

impl Maven {
    fn read(s: &str) -> Option<Maven> {
        Some(Maven {
            items: read_maven(s)?,
            tokens: read_tokens(&s.to_ascii_lowercase())?,
        })
    }
}

/// An item of a `GenericVersion`, in the order of its kinds.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Token {
    /// A known qualifier: below zero before the release, above it after.
    Word(i8),
    Text(String),
    Num(Num),
}

impl Token {
    fn read(s: &str, digits: bool, digit_follows: bool) -> Token {
        if digits {
            return Num::read(s).map_or_else(|| Token::Num(Num::zero()), Token::Num);
        }
        Token::Word(match s {
            "a" if digit_follows => -5,
            "b" if digit_follows => -4,
            "m" if digit_follows => -3,
            "alpha" => -5,
            "beta" => -4,
            "milestone" => -3,
            "cr" | "rc" => -2,
            "snapshot" => -1,
            "ga" | "final" | "release" => 0,
            "sp" => 1,
            _ => return Token::Text(s.to_string()),
        })
    }

    fn is_number(&self) -> bool {
        matches!(self, Token::Num(_))
    }

    /// Against nothing at all.
    fn sign(&self) -> Ordering {
        match self {
            Token::Word(n) => n.cmp(&0),
            Token::Text(_) => Ordering::Greater,
            Token::Num(n) if n.is_zero() => Ordering::Equal,
            Token::Num(_) => Ordering::Greater,
        }
    }
}

/// Parts end at `.`, `-`, `_` and between digits and letters; an empty one is
/// a zero.
fn read_tokens(s: &str) -> Option<Vec<Token>> {
    let bytes = s.as_bytes();
    let mut tokens = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        let rest = bytes.get(at..).unwrap_or_default();
        let digits = rest.first().is_some_and(u8::is_ascii_digit);
        let len = rest
            .iter()
            .take_while(|b| !matches!(b, b'.' | b'-' | b'_') && b.is_ascii_digit() == digits)
            .count();
        let next = rest.get(len);
        let text = s.get(at..at + len)?;
        at += len + usize::from(next.is_some_and(|b| matches!(b, b'.' | b'-' | b'_')));
        // At the end these are the lowest and the highest version there is.
        if at >= bytes.len() && matches!(text, "min" | "max") {
            return None;
        }
        let digit_follows = next.is_some_and(u8::is_ascii_digit);
        tokens.push(Token::read(text, digits || len == 0, digit_follows));
    }
    // What says nothing goes from the end of each run of numbers or words.
    let mut run_end = tokens.len();
    for i in (1..tokens.len()).rev() {
        let (Some(token), Some(before)) = (tokens.get(i), tokens.get(i - 1)) else {
            break;
        };
        let last = tokens
            .get(i + 1)
            .is_none_or(|t| t.is_number() != token.is_number());
        if last {
            run_end = i;
        }
        let whole_run = i + 1 == tokens.len() || before.is_number() == token.is_number();
        if run_end == i && whole_run && token.sign() == Ordering::Equal {
            tokens.remove(i);
            run_end = i - 1;
        }
    }
    Some(tokens)
}

fn tokens_order(a: &[Token], b: &[Token]) -> Ordering {
    // Where one of the two has nothing to compare with.
    let rest = |t: &[Token], from: usize, number: Option<bool>| {
        t.iter()
            .skip(from)
            .filter(|t| number.is_none_or(|n| n == t.is_number()))
            .map(Token::sign)
            .find(|o| *o != Ordering::Equal)
            .unwrap_or(Ordering::Equal)
    };
    let mut number = true;
    for i in 0.. {
        let (x, y) = match (a.get(i), b.get(i)) {
            (None, None) => break,
            (None, Some(_)) => return rest(b, i, None).reverse(),
            (Some(_), None) => return rest(a, i, None),
            (Some(x), Some(y)) => (x, y),
        };
        if x.is_number() != y.is_number() {
            return if x.is_number() == number {
                rest(a, i, Some(number))
            } else {
                rest(b, i, Some(number)).reverse()
            };
        }
        if x != y {
            return x.cmp(y);
        }
        number = x.is_number();
    }
    Ordering::Equal
}

/// An item of a `ComparableVersion`.
#[derive(Debug, Clone)]
pub(super) enum Item {
    Num(Num),
    /// A qualifier, its aliases resolved.
    Text(String),
    /// What follows a `-`, or a change between digits and letters.
    List(Vec<Item>),
}

impl Item {
    fn text(s: &str, digit_follows: bool) -> Item {
        let s = match s {
            "a" if digit_follows => "alpha",
            "b" if digit_follows => "beta",
            "m" if digit_follows => "milestone",
            "ga" | "final" | "release" => "",
            "cr" => "rc",
            s => s,
        };
        Item::Text(s.to_string())
    }

    fn is_null(&self) -> bool {
        match self {
            Item::Num(n) => n.is_zero(),
            Item::Text(t) => t.is_empty(),
            Item::List(l) => l.is_empty(),
        }
    }
}

/// The known qualifiers are below or above the release in this order, and an
/// unknown one is above them all.
fn qualifier_rank(t: &str) -> u8 {
    match t {
        "alpha" => 0,
        "beta" => 1,
        "milestone" => 2,
        "rc" => 3,
        "snapshot" => 4,
        "" => 5,
        "sp" => 6,
        _ => 7,
    }
}

fn read_maven(s: &str) -> Option<Vec<Item>> {
    // `ComparableVersion` takes any text. One that starts with a letter is a
    // property, a keyword (`LATEST`), a branch or a commit, and one that ends
    // with `+` is a Gradle prefix: no place among versions for these.
    let readable = s.starts_with(|c: char| c.is_ascii_digit())
        && !s.ends_with('+')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'));
    if !readable {
        return None;
    }
    let s = s.to_ascii_lowercase();
    // The lists are nested, each the last item of the one before it: kept
    // flat here, outermost first.
    let mut lists: Vec<Vec<Item>> = vec![Vec::new()];
    fn add(lists: &mut [Vec<Item>], item: Item) {
        if let Some(l) = lists.last_mut() {
            l.push(item);
        }
    }
    let item = |digits: bool, t: &str| -> Option<Item> {
        if digits {
            // Maven takes ten or more zeros for a number above zero.
            let n = Num::read(t).filter(|n| !(n.is_zero() && t.len() > 9))?;
            Some(Item::Num(n))
        } else {
            Some(Item::text(t, false))
        }
    };
    let mut digits = false;
    let mut start = 0;
    for (i, c) in s.bytes().enumerate() {
        match c {
            b'.' | b'-' => {
                let new = if i == start {
                    Item::Num(Num::zero())
                } else {
                    item(digits, &s[start..i])?
                };
                add(&mut lists, new);
                start = i + 1;
                if c == b'-' {
                    lists.push(Vec::new());
                }
            }
            b'0'..=b'9' => {
                if !digits && i > start {
                    if lists.last().is_some_and(|l| !l.is_empty()) {
                        lists.push(Vec::new());
                    }
                    add(&mut lists, Item::text(&s[start..i], true));
                    start = i;
                    lists.push(Vec::new());
                }
                digits = true;
            }
            _ => {
                if digits && i > start {
                    add(&mut lists, item(true, &s[start..i])?);
                    start = i;
                    lists.push(Vec::new());
                }
                digits = false;
            }
        }
    }
    if s.len() > start {
        if !digits && lists.last().is_some_and(|l| !l.is_empty()) {
            lists.push(Vec::new());
        }
        add(&mut lists, item(digits, &s[start..])?);
    }
    // From the innermost out: the null items at the end go, also those
    // before a list.
    let mut inner: Option<Vec<Item>> = None;
    while let Some(mut list) = lists.pop() {
        list.extend(inner.take().map(Item::List));
        let mut i = list.len();
        while i > 0 {
            i -= 1;
            match list.get(i) {
                Some(item) if item.is_null() => {
                    list.remove(i);
                }
                Some(Item::List(_)) => {}
                _ => break,
            }
        }
        inner = Some(list);
    }
    inner
}

/// Where the rest of a version lies against nothing at all.
fn sign(items: &[Item]) -> Ordering {
    for item in items {
        let o = match item {
            Item::Num(n) if n.is_zero() => Ordering::Equal,
            Item::Num(_) => Ordering::Greater,
            Item::Text(t) => qualifier_rank(t).cmp(&qualifier_rank("")),
            Item::List(l) => sign(l),
        };
        if o != Ordering::Equal {
            return o;
        }
    }
    Ordering::Equal
}

/// Maven's order. It runs in circles where a number, a qualifier and a list
/// meet at one place: `2.14.1-alpha > 2.14.1.redhat-1 > 2.14.1 >
/// 2.14.1-alpha`. Two versions that differ in such a way, and that the
/// version they share the start of puts the other way round, have no order.
fn maven_order(a: &[Item], b: &[Item]) -> Option<Ordering> {
    for i in 0..a.len().max(b.len()) {
        let (rest_a, rest_b) = (
            a.get(i..).unwrap_or_default(),
            b.get(i..).unwrap_or_default(),
        );
        let direct = match (a.get(i), b.get(i)) {
            (Some(Item::Num(x)), Some(Item::Num(y))) => x.cmp(y),
            (Some(Item::Text(x)), Some(Item::Text(y))) => {
                let (rx, ry) = (qualifier_rank(x), qualifier_rank(y));
                rx.cmp(&ry).then_with(|| x.cmp(y))
            }
            (Some(Item::List(x)), Some(Item::List(y))) => maven_order(x, y)?,
            (Some(x), Some(y)) => {
                // A qualifier is below a list, and a list below a number.
                let rank = |item: &Item| match item {
                    Item::Text(_) => 0,
                    Item::List(_) => 1,
                    Item::Num(_) => 2,
                };
                let direct = rank(x).cmp(&rank(y));
                let against_the_start = sign(rest_a).cmp(&sign(rest_b));
                if against_the_start == direct.reverse() {
                    return None;
                }
                direct
            }
            (Some(x), None) => sign(std::slice::from_ref(x)),
            (None, Some(y)) => sign(std::slice::from_ref(y)).reverse(),
            (None, None) => Ordering::Equal,
        };
        if direct != Ordering::Equal {
            return Some(direct);
        }
    }
    Some(Ordering::Equal)
}

// ---------------------------------------------------------------------------
// Gradle
// ---------------------------------------------------------------------------

/// The parts of a version, and how many of them are its base: those before
/// the first separator that is no `.`, and before the first change between
/// digits and letters. `1.2.3-rc-1` has the base `1.2.3`.
#[derive(Debug, Clone)]
pub(super) struct Gradle {
    text: String,
    parts: Vec<String>,
    base: usize,
    /// How much of the text is the base. `3-` has the parts of `3`, and more
    /// text: it is no release.
    base_text: usize,
}

impl Gradle {
    fn base(&self) -> &[String] {
        self.parts.get(..self.base).unwrap_or(&self.parts)
    }

    fn is_qualified(&self) -> bool {
        self.base_text < self.text.len()
    }

    /// Two bases are the same one by their text.
    fn has_base_of(&self, v: &Gradle) -> bool {
        self.text.get(..self.base_text) == v.text.get(..v.base_text)
    }

    /// Whether Gradle does not take it for a release. It goes by the end of
    /// the text and by its case.
    fn is_snapshot(&self) -> bool {
        self.text.ends_with("SNAPSHOT") || is_timestamped(&self.text)
    }

    /// Whether it is a snapshot that Gradle keeps over what is lower and no
    /// base version. `1.5-1SNAPSHOT` is none, and no release either.
    fn is_maven_snapshot(&self) -> bool {
        self.text.ends_with("-SNAPSHOT") || is_timestamped(&self.text)
    }

    /// `1.5-1-SNAPSHOT` of `1.5`.
    fn is_snapshot_of(&self, v: &Gradle) -> bool {
        self.is_snapshot() && self.is_qualified() && !v.is_qualified() && self.has_base_of(v)
    }
}

/// One build of a snapshot: `1.5-20240101.123456-7` of `1.5-SNAPSHOT`.
fn is_timestamped(text: &str) -> bool {
    let mut ends = text.rsplitn(3, '-');
    let (build, time, version) = (ends.next(), ends.next(), ends.next());
    let time = time.and_then(|t| t.split_once('.'));
    version.is_some_and(|v| !v.is_empty())
        && build.is_some_and(is_digits)
        && time.is_some_and(|(day, second)| {
            (day.len(), second.len()) == (8, 6) && is_digits(day) && is_digits(second)
        })
}

/// Parts end at `.`, `-`, `_`, `+` and between digits and letters.
fn read_gradle(s: &str) -> Option<Gradle> {
    let readable = s.starts_with(|c: char| c.is_ascii_digit())
        && !s.ends_with('+')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'));
    if !readable {
        return None;
    }
    let mut parts = Vec::new();
    let mut start = 0;
    let mut digits = false;
    let mut base = None;
    for (i, c) in s.bytes().enumerate() {
        if matches!(c, b'.' | b'-' | b'_' | b'+') {
            parts.push(s[start..i].to_string());
            if c != b'.' {
                base.get_or_insert((parts.len(), i));
            }
            start = i + 1;
            digits = false;
        } else if c.is_ascii_digit() != digits {
            if i > start {
                parts.push(s[start..i].to_string());
                base.get_or_insert((parts.len(), i));
                start = i;
            }
            digits = c.is_ascii_digit();
        }
    }
    if s.len() > start {
        parts.push(s[start..].to_string());
    }
    // Gradle takes a number that is too long for 64 bits for a text.
    let long = |p: &String| is_digits(p) && p.len() > 18;
    let (base, base_text) = base.unwrap_or((parts.len(), s.len()));
    (!parts.iter().any(long)).then(|| Gradle {
        text: s.to_string(),
        parts,
        base,
        base_text,
    })
}

fn gradle_order(a: &[String], b: &[String]) -> Option<Ordering> {
    // An unknown text is between `dev` and `rc`.
    fn rank(p: &str) -> u8 {
        match p.to_ascii_lowercase().as_str() {
            "dev" => 0,
            "rc" => 2,
            "snapshot" => 3,
            "final" => 4,
            "ga" => 5,
            "release" => 6,
            "sp" => 7,
            _ => 1,
        }
    }
    for (x, y) in a.iter().zip(b) {
        if x == y {
            continue;
        }
        let o = match (Num::read(x), Num::read(y)) {
            (Some(x), Some(y)) => x.cmp(&y),
            (Some(_), None) => Ordering::Greater,
            (None, Some(_)) => Ordering::Less,
            (None, None) => match rank(x).cmp(&rank(y)) {
                Ordering::Equal if rank(x) == 1 => x.cmp(y),
                // `RC` and `rc`: Gradle stops here and calls `1-RC-1` and
                // `1-rc-2` equal, which its own `1-rc-1` contradicts.
                Ordering::Equal => return None,
                o => o,
            },
        };
        if o != Ordering::Equal {
            return Some(o);
        }
    }
    // What is longer by a number is above, and by a text below.
    let longer = |rest: Option<&String>| match rest {
        None => Ordering::Equal,
        Some(p) if is_digits(p) => Ordering::Greater,
        Some(_) => Ordering::Less,
    };
    Some(match a.len().cmp(&b.len()) {
        Ordering::Greater => longer(a.get(b.len())),
        _ => longer(b.get(a.len())).reverse(),
    })
}

// ---------------------------------------------------------------------------
// NuGet
// ---------------------------------------------------------------------------

/// One to four numbers and labels.
#[derive(Debug, Clone)]
pub(super) struct Nuget {
    nums: Vec<Num>,
    labels: Vec<String>,
}

/// The largest `int`.
const INT_MAX: &str = "2147483647";

impl Nuget {
    fn read(s: &str) -> Option<Nuget> {
        let (s, _) = without_build(s)?;
        let (nums, labels) = match s.split_once('-') {
            Some((nums, labels)) => (nums, semver_pre(labels)?),
            None => (s, Vec::new()),
        };
        let nums = nums
            .split('.')
            .take(5)
            .map(|n| Num::read(n).filter(|n| n.at_most(INT_MAX)))
            .collect::<Option<Vec<_>>>()?;
        (nums.len() <= 4).then_some(Nuget { nums, labels })
    }

    fn order(&self, other: &Nuget) -> Ordering {
        let o = padded(&self.nums, &other.nums);
        if o != Ordering::Equal {
            return o;
        }
        match (self.labels.is_empty(), other.labels.is_empty()) {
            (true, true) => return Ordering::Equal,
            (true, false) => return Ordering::Greater,
            (false, true) => return Ordering::Less,
            (false, false) => {}
        }
        // As `int.TryParse`: a number too long for an `int` is a text, and
        // the label `-1` is a number below zero.
        let int = |l: &str| l.parse::<i32>().ok();
        for (x, y) in self.labels.iter().zip(&other.labels) {
            let o = match (int(x), int(y)) {
                (Some(x), Some(y)) => x.cmp(&y),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => x.to_ascii_uppercase().cmp(&y.to_ascii_uppercase()),
            };
            if o != Ordering::Equal {
                return o;
            }
        }
        self.labels.len().cmp(&other.labels.len())
    }
}

// ---------------------------------------------------------------------------
// Bazel
// ---------------------------------------------------------------------------

/// `RELEASE[-PRERELEASE][+BUILD]`, both of dot-separated identifiers. The
/// release takes any number of them, letters too, and is not padded:
/// `1.0 < 1.0.0`.
#[derive(Debug, Clone)]
pub(super) struct Bazel {
    release: Vec<String>,
    pre: Vec<String>,
}

impl Bazel {
    fn read(s: &str) -> Option<Bazel> {
        let (s, _) = without_build(s)?;
        let list = |s: &str| -> Option<Vec<String>> {
            s.split('.')
                .map(|id| is_identifier(id).then(|| id.to_string()))
                .collect()
        };
        let (release, pre) = match s.split_once('-') {
            Some((release, pre)) => (release, list(pre)?),
            None => (s, Vec::new()),
        };
        // `latest`, a branch or a commit is no version to place.
        if !release.starts_with(|c: char| c.is_ascii_digit()) {
            return None;
        }
        Some(Bazel {
            release: list(release)?,
            pre,
        })
    }

    fn order(&self, other: &Bazel) -> Ordering {
        identifiers_order(&self.release, &other.release)
            .then_with(|| semver_pre_order(&self.pre, &other.pre))
    }
}

// ---------------------------------------------------------------------------
// Tags
// ---------------------------------------------------------------------------

/// The place of a tag among tags of any ecosystem, to rank by and nothing
/// else. It is a total order, unlike that of [`Version`]: a list of parts is
/// compared part by part, and what a part can be has one order.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TagRank(Vec<TagPart>);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TagPart {
    /// `alpha`, `beta`, `milestone`, `rc`, `snapshot`.
    Before(u8),
    /// The end of the tag: `1.0-rc1`, `1.0`, `1.0-sp1`, `1.0.1`.
    End,
    /// `sp` and any other word.
    After(u8, String),
    /// A number that is not of the release: `1.0-1`.
    Revision(Num),
    Num(Num),
}

impl TagRank {
    /// Read a tag that is a version, with or without `v`.
    pub fn read(tag: &str) -> Option<TagRank> {
        let s = tag.strip_prefix('v').unwrap_or(tag);
        if s.len() > MAX_LEN || !s.starts_with(|c: char| c.is_ascii_digit()) || !s.is_ascii() {
            return None;
        }
        let s = s.to_ascii_lowercase();
        let mut parts = Vec::new();
        // How many parts are numbers of the release, and whether it goes on.
        let (mut release, mut in_release) = (0, true);
        for piece in s.split_inclusive(|c: char| !c.is_ascii_alphanumeric()) {
            let mut rest = piece.trim_end_matches(|c: char| !c.is_ascii_alphanumeric());
            let ends = rest.len() < piece.len() && !piece.ends_with('.');
            while let Some(first) = rest.chars().next() {
                let digits = first.is_ascii_digit();
                let end = rest
                    .find(|c: char| c.is_ascii_digit() != digits)
                    .unwrap_or(rest.len());
                let (text, tail) = rest.split_at(end);
                rest = tail;
                let digit_follows = !tail.is_empty();
                in_release &= digits;
                parts.push(match text {
                    _ if in_release => TagPart::Num(Num::read(text)?),
                    _ if digits => TagPart::Revision(Num::read(text)?),
                    "ga" | "final" | "release" => continue,
                    "a" if digit_follows => TagPart::Before(0),
                    "b" if digit_follows => TagPart::Before(1),
                    "m" if digit_follows => TagPart::Before(2),
                    "cr" => TagPart::Before(3),
                    _ => match qualifier_rank(text) {
                        rank @ 0..5 => TagPart::Before(rank),
                        rank => TagPart::After(rank, text.to_string()),
                    },
                });
                if in_release {
                    release = parts.len();
                }
            }
            in_release &= !ends;
        }
        // `1.0` is `1`.
        while release > 1 && matches!(parts.get(release - 1), Some(TagPart::Num(n)) if n.is_zero())
        {
            release -= 1;
            parts.remove(release);
        }
        parts.push(TagPart::End);
        Some(TagRank(parts))
    }
}
