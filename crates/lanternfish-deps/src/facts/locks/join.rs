//! What the joins of modules and lockfiles share. The formats' own rules are
//! in [`super::npm::join`] and [`super::cargo::join`].
//!
//! A package that comes in through a new module or a new declaration is
//! missing from a lockfile that was not refreshed, also if that is one of
//! another package that the lockfile holds. So a module's starts are read
//! only if everything that decides on the content of the lockfile was read
//! and agrees with it. What cannot be compared is said to be so. The formats'
//! modules list what decides.
//!
//! Manifests and lockfiles state addresses, and those can hold credentials.
//! They are compared here and go nowhere else: the result of a join is a
//! state, a reason and entry numbers.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use super::npm::semver;
use super::{
    LockCaps, LockFormat, LockModule, LockOccurrence, LockReason, StartsReason, StartsState,
};
use crate::model::{DiagCode, Diagnostic, Ecosystem, ModuleIdx, Severity};
use crate::parser::SourceFile;
use crate::version::{Range, Version, parse_range};

/// Something is declared that the lockfile does not have so.
pub(super) const STALE: StartsState = StartsState::Partial(StartsReason::StaleLockfile);

/// Something is declared that nothing in the lockfile can confirm.
pub(super) const NOT_COMPARED: StartsState =
    StartsState::Partial(StartsReason::DeclarationNotCompared);

/// Something that is reached needs a package that the lockfile lacks.
pub(super) const MISSING: StartsState = StartsState::Partial(StartsReason::PackageMissing);

/// Which of `n` entries lead to one of `to`, those themselves included.
/// `edges`: each from who needs to what is needed.
pub(super) fn leading_to(
    n: usize,
    edges: impl Iterator<Item = (u32, u32)>,
    to: impl IntoIterator<Item = u32>,
) -> Vec<bool> {
    let mut users: Vec<Vec<u32>> = vec![Vec::new(); n];
    for (user, needed) in edges {
        users[needed as usize].push(user);
    }
    let mut out = vec![false; n];
    let mut next: Vec<u32> = to.into_iter().collect();
    while let Some(i) = next.pop() {
        if !std::mem::replace(&mut out[i as usize], true) {
            next.append(&mut users[i as usize]);
        }
    }
    out
}

/// The files that were not read in full, by the notes the parsers left on
/// them: the same ones that [`crate::facts::indirect`] looks for.
pub(crate) fn cut_files(notes: &[Diagnostic]) -> HashSet<String> {
    notes
        .iter()
        .filter(|d| {
            d.severity == Severity::Warn
                && matches!(
                    d.code,
                    DiagCode::SizeCap
                        | DiagCode::DepthCap
                        | DiagCode::CountCap
                        | DiagCode::ParseError
                        | DiagCode::NotUtf8
                        | DiagCode::MissingBlob
                        | DiagCode::ExcludedByConfig
                )
        })
        .map(|d| d.provenance.path.clone())
        .collect()
}

/// A text by where it lies, so that a known one is not read again, however
/// many declarations inherit it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Place<'t>(pub(crate) &'t str);

impl PartialEq for Place<'_> {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self.0, other.0)
    }
}

impl Eq for Place<'_> {}

impl std::hash::Hash for Place<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        std::ptr::hash(self.0, state);
    }
}

#[cfg(test)]
thread_local! {
    /// How often a version was compared with a range.
    pub(super) static COMPARED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How often a range or a version was parsed.
    pub(super) static PARSED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Texts that are parsed once each, as numbers.
#[derive(Debug)]
struct Parsed<'t, T> {
    places: HashMap<Place<'t>, u32>,
    texts: HashMap<&'t str, u32>,
    all: Vec<Option<T>>,
}

impl<'t, T> Parsed<'t, T> {
    fn new() -> Self {
        Parsed {
            places: HashMap::new(),
            texts: HashMap::new(),
            all: Vec::new(),
        }
    }

    fn number(&mut self, text: &'t str, parse: impl FnOnce(&'t str) -> Option<T>) -> u32 {
        if let Some(n) = self.places.get(&Place(text)) {
            return *n;
        }
        let next = self.all.len() as u32;
        let n = *self.texts.entry(text).or_insert(next);
        if n == next {
            #[cfg(test)]
            PARSED.with(|n| n.set(n.get() + 1));
            self.all.push(parse(text));
        }
        self.places.insert(Place(text), n);
        n
    }

    fn get(&self, n: u32) -> Option<&T> {
        self.all.get(n as usize)?.as_ref()
    }
}

/// What a text means where a range can stand.
#[derive(Debug)]
enum Meaning<'t> {
    /// npm has rules of its own.
    Npm(semver::Meaning, usize),
    Cargo(RangeText<'t>),
}

#[derive(Debug)]
enum Known<'t> {
    Npm(semver::Version, usize),
    Cargo(VersionText<'t>),
}

#[derive(Debug)]
struct RangeText<'t> {
    text: &'t str,
    whole: Range,
    /// The alternatives that can name a pre-release.
    alternatives: Vec<Alternative<'t>>,
}

#[derive(Debug)]
struct Alternative<'t> {
    text: &'t str,
    range: Option<Range>,
}

#[derive(Debug)]
struct VersionText<'t> {
    text: &'t str,
    version: Version,
    /// `1.0.0` and `rc.1` of `1.0.0-rc.1`.
    prerelease: Option<(&'t str, &'t str)>,
}

fn meaning(ecosystem: Ecosystem, text: &str) -> Option<Meaning<'_>> {
    match ecosystem {
        Ecosystem::Npm => Some(Meaning::Npm(semver::Meaning::of(text), text.trim().len())),
        _ => range_text(ecosystem, text).map(Meaning::Cargo),
    }
}

fn known(ecosystem: Ecosystem, text: &str) -> Option<Known<'_>> {
    match ecosystem {
        Ecosystem::Npm => semver::Version::parse(text).map(|v| Known::Npm(v, text.trim().len())),
        _ => version_text(text).map(Known::Cargo),
    }
}

fn range_text(ecosystem: Ecosystem, text: &str) -> Option<RangeText<'_>> {
    let whole = parse_range(ecosystem, text)?;
    // A text that is a range is not long, but for blanks around it.
    let text = text.trim();
    let alternatives = text
        .split("||")
        .filter(|a| a.contains('-'))
        .map(|a| Alternative {
            text: a,
            range: parse_range(ecosystem, a),
        })
        .collect();
    Some(RangeText {
        text,
        whole,
        alternatives,
    })
}

fn version_text(text: &str) -> Option<VersionText<'_>> {
    let version = Version::parse(text)?;
    Some(VersionText {
        text: text.trim(),
        version,
        prerelease: text.split('+').next().unwrap_or(text).split_once('-'),
    })
}

/// Whether versions satisfy ranges, for one lockfile and the manifests it is
/// in force for. All of them are text that anyone can have written: each is
/// parsed once and each pair is compared once, and the work is capped.
#[derive(Debug)]
pub(super) struct Ranges<'t> {
    ecosystem: Ecosystem,
    ranges: Parsed<'t, Meaning<'t>>,
    versions: Parsed<'t, Known<'t>>,
    answers: HashMap<(u32, u32), Option<bool>>,
    left: usize,
}

impl<'t> Ranges<'t> {
    /// `size`: how many declarations and entries there are.
    pub(super) fn new(ecosystem: Ecosystem, size: usize, caps: &LockCaps) -> Self {
        Ranges {
            ecosystem,
            ranges: Parsed::new(),
            versions: Parsed::new(),
            answers: HashMap::new(),
            // In proportion to what was read, so that many small lockfiles
            // cannot do what one large one cannot.
            left: caps
                .comparisons
                .min(caps.candidates.saturating_mul(size.max(1))),
        }
    }

    /// Whether a version satisfies a range, in the grammar of npm or Cargo.
    /// `None`: the text is no range that we understand, or no version, or the
    /// order of two pre-releases is in doubt, or the comparisons are used up.
    pub(super) fn satisfied(&mut self, range: &'t str, version: &'t str) -> Option<bool> {
        let ecosystem = self.ecosystem;
        let r = self.ranges.number(range, |t| meaning(ecosystem, t));
        let v = self.versions.number(version, |t| known(ecosystem, t));
        if let Some(known) = self.answers.get(&(r, v)) {
            return *known;
        }
        let (range, version) = (self.ranges.get(r)?, self.versions.get(v)?);
        let left = &mut self.left;
        let compared = match (range, version) {
            (Meaning::Cargo(range), Known::Cargo(version)) => compare(range, version, left),
            (Meaning::Npm(semver::Meaning::Range(range), a), Known::Npm(version, b)) => {
                #[cfg(test)]
                COMPARED.with(|n| n.set(n.get() + 1));
                spend(left, 1 + (a + b) / 64).map(|()| Some(range.has(version)))
            }
            _ => return None,
        };
        match compared {
            Ok(answer) => {
                self.answers.insert((r, v), answer);
                answer
            }
            Err(UsedUp) => {
                self.left = 0;
                None
            }
        }
    }

    /// Whether npm takes a text for a tag, like `latest`.
    pub(super) fn is_tag(&mut self, text: &'t str) -> bool {
        let ecosystem = self.ecosystem;
        let n = self.ranges.number(text, |t| meaning(ecosystem, t));
        let meaning = self.ranges.get(n);
        matches!(meaning, Some(Meaning::Npm(semver::Meaning::Tag, _)))
    }
}

/// [`LockCaps::comparisons`] is reached.
struct UsedUp;

fn spend(left: &mut usize, work: usize) -> Result<(), UsedUp> {
    *left = left.checked_sub(work).ok_or(UsedUp)?;
    Ok(())
}

fn compare(
    range: &RangeText<'_>,
    version: &VersionText<'_>,
    left: &mut usize,
) -> Result<Option<bool>, UsedUp> {
    // A long text counts for more than one.
    let mut spend = |work: usize| spend(left, work);
    spend(1 + (range.text.len() + version.text.len()) / 64)?;
    #[cfg(test)]
    COMPARED.with(|n| n.set(n.get() + 1));
    let v = &version.version;
    let Some((core, tag)) = version.prerelease else {
        return Ok(Some(range.whole.contains(v)));
    };
    // A pre-release satisfies only an alternative that names a pre-release
    // of the same version: `2.0.0-rc.1` is below 2 and still not in `^1`.
    let mut in_doubt = false;
    for alternative in &range.alternatives {
        let mut named = false;
        // [`Version`] serves every ecosystem and takes `rc10` for more than
        // `rc2`. In npm and Cargo that is text, and less.
        let mut orders_agree = true;
        for (at, _) in alternative.text.match_indices('-') {
            // Not the end of a longer number.
            let same_core = alternative.text[..at]
                .strip_suffix(core)
                .is_some_and(|b| !b.ends_with(|c: char| c.is_ascii_digit() || c == '.'));
            if !same_core {
                continue;
            }
            let other = &alternative.text[at + 1..];
            let end = other.find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '-'));
            let other = &other[..end.unwrap_or(other.len())];
            named = true;
            spend(1 + (tag.len() + other.len()) / 16)?;
            orders_agree = Version::parse(&format!("{core}-{other}"))
                .is_some_and(|o| v.cmp(&o) == prerelease_order(tag, other));
            if !orders_agree {
                break;
            }
        }
        if !named {
            continue;
        }
        if !orders_agree {
            in_doubt = true;
            continue;
        }
        match &alternative.range {
            None => return Ok(None),
            Some(r) if r.contains(v) => return Ok(Some(true)),
            Some(_) => {}
        }
    }
    Ok((!in_doubt).then_some(false))
}

/// The order of two pre-releases of one version (SemVer 2.0, section 11).
fn prerelease_order(a: &str, b: &str) -> Ordering {
    let is_number = |s: &str| s.bytes().all(|c| c.is_ascii_digit());
    let (mut a, mut b) = (a.split('.'), b.split('.'));
    loop {
        let order = match (a.next(), b.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => Ordering::Less,
            (Some(_), None) => Ordering::Greater,
            (Some(x), Some(y)) => match (is_number(x), is_number(y)) {
                (true, true) => {
                    let (x, y) = (x.trim_start_matches('0'), y.trim_start_matches('0'));
                    x.len().cmp(&y.len()).then_with(|| x.cmp(y))
                }
                (true, false) => Ordering::Less,
                (false, true) => Ordering::Greater,
                (false, false) => x.cmp(y),
            },
        };
        if order != Ordering::Equal {
            return order;
        }
    }
}

/// What a module's starts are known to be before its declarations are
/// compared.
pub(super) fn before_comparing(in_full: bool, declares: bool, entries_read: bool) -> StartsState {
    if !in_full {
        StartsState::Partial(StartsReason::ManifestNotRead)
    } else if declares && !entries_read {
        StartsState::LockfileNotRead
    } else {
        StartsState::Read
    }
}

/// The occurrence of a lockfile that no reader reads yet, for the modules
/// `(module, manifest read in full, declares something)` it is in force for.
pub(crate) fn not_parsed(
    file: &SourceFile,
    format: LockFormat,
    modules: impl IntoIterator<Item = (ModuleIdx, bool, bool)>,
) -> LockOccurrence {
    let mut o = LockOccurrence::unread(
        file.path.clone(),
        file.blob_oid.clone(),
        format,
        LockReason::FormatNotParsed,
    );
    o.modules = modules
        .into_iter()
        .map(|(module, in_full, declares)| LockModule {
            module,
            state: before_comparing(in_full, declares, false),
            starts: Vec::new(),
        })
        .collect();
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A place is an address and a length: neither the same text elsewhere
    /// nor another one that starts there.
    #[test]
    fn a_place_is_not_its_text() {
        let text = "aab";
        assert_eq!(Place(&text[..1]), Place(&text[..1]));
        assert_ne!(Place(&text[..1]), Place(&text[1..2]));
        assert_ne!(Place(&text[..1]), Place(&text[..2]));
    }

    fn ranges(comparisons: usize, candidates: usize, size: usize) -> Ranges<'static> {
        let caps = LockCaps {
            comparisons,
            candidates,
            ..LockCaps::DEFAULT
        };
        Ranges::new(Ecosystem::Cargo, size, &caps)
    }

    const VERSIONS: [&str; 8] = [
        "1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0", "1.6.0", "1.7.0",
    ];

    /// How many of [`VERSIONS`] can be compared.
    fn compared(comparisons: usize, candidates: usize, size: usize) -> usize {
        let mut ranges = ranges(comparisons, candidates, size);
        let known = |v: &&&'static str| ranges.satisfied("1", v).is_some();
        VERSIONS.iter().filter(known).count()
    }

    #[test]
    fn the_comparisons_are_capped_in_all_and_in_proportion() {
        assert_eq!(compared(100, 100, 100), 8);
        assert_eq!(compared(5, 100, 100), 5);
        assert_eq!(compared(100, 3, 2), 6);
        // For nothing at all as for one.
        assert_eq!(compared(100, 3, 0), 3);
    }

    /// An answer belongs to one range and one version.
    #[test]
    fn each_range_has_its_own_answer_for_each_version() {
        let mut all = ranges(100, 100, 100);
        for _ in 0..2 {
            assert_eq!(all.satisfied("=1.0.0", "1.0.0"), Some(true));
            assert_eq!(all.satisfied("=1.0.0", "1.1.0"), Some(false));
            assert_eq!(all.satisfied("=1.1.0", "1.0.0"), Some(false));
            assert_eq!(all.satisfied("=1.1.0", "1.1.0"), Some(true));
        }
    }

    /// A long text takes more of what is left, and once there is too little
    /// for one there is nothing for a shorter one.
    #[test]
    fn a_long_text_counts_for_more_than_one() {
        const LONG: &str = ">=1.0.0, >=1.0.0, >=1.0.0, >=1.0.0, >=1.0.0, >=1.0.0, >=1.0.0, \
                            >=1.0.0, >=1.0.0, >=1.0.0, >=1.0.0, >=1.0.0, >=1.0.0, >=1.0.0, \
                            >=1.0.0, >=1.0.0";
        let cost = 1 + (LONG.len() + "1.0.0".len()) / 64;
        assert_eq!(cost, 3);
        let of = |left: usize| {
            let mut all = ranges(left, 100, 100);
            let long = all.satisfied(LONG, "1.0.0");
            (long, all.satisfied("1", "1.0.0"))
        };
        assert_eq!(of(cost + 1), (Some(true), Some(true)));
        assert_eq!(of(cost), (Some(true), None));
        assert_eq!(of(cost - 1), (None, None));
    }

    /// The blanks around a text are no part of it, and take nothing.
    #[test]
    fn blanks_around_a_text_do_not_count() {
        let (range, version) = (
            " ".repeat(1000) + "1",
            "1.0.0".to_string() + &" ".repeat(1000),
        );
        for (range, version) in [(&range[..], "1.0.0"), ("1", &version[..])] {
            let caps = LockCaps {
                comparisons: 1,
                ..LockCaps::DEFAULT
            };
            let mut all = Ranges::new(Ecosystem::Cargo, 1, &caps);
            assert_eq!(all.satisfied(range, version), Some(true));
        }
    }
}
