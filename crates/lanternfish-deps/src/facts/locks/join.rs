//! What the joins of modules and lockfiles share. The formats' own rules are
//! in [`super::npm::join`] and [`super::cargo::join`].
//!
//! A package that comes in through a new module or a new declaration is
//! missing from a lockfile that was not refreshed. So a module's starts are
//! read only if everything its manifest declares was found in the lockfile
//! and agrees with it. What cannot be compared is said to be so.
//!
//! Manifests and lockfiles state addresses, and those can hold credentials.
//! They are compared here and go nowhere else: the result of a join is a
//! state, a reason and entry numbers.

use std::cmp::Ordering;
use std::collections::HashSet;

use super::{LockFormat, LockModule, LockOccurrence, LockReason, StartsReason, StartsState};
use crate::model::{DiagCode, Diagnostic, Ecosystem, ModuleIdx, Severity};
use crate::parser::SourceFile;
use crate::version::{Version, parse_range};

/// Something is declared that the lockfile does not have so.
pub(super) const STALE: StartsState = StartsState::Partial(StartsReason::StaleLockfile);

/// Something is declared that nothing in the lockfile can confirm.
pub(super) const NOT_COMPARED: StartsState =
    StartsState::Partial(StartsReason::DeclarationNotCompared);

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

/// Whether a version satisfies a range, in the grammar of npm or Cargo.
/// `None`: the text is no range that we understand, or no version, or the
/// order of two pre-releases is in doubt.
pub(super) fn satisfies(ecosystem: Ecosystem, range: &str, version: &str) -> Option<bool> {
    let v = Version::parse(version)?;
    let whole = parse_range(ecosystem, range)?;
    let number = version.split('+').next().unwrap_or(version);
    let Some((core, tag)) = number.split_once('-') else {
        return Some(whole.contains(&v));
    };
    // A pre-release satisfies only an alternative that names a pre-release
    // of the same version: `2.0.0-rc.1` is below 2 and still not in `^1`.
    let mut in_doubt = false;
    for alternative in range.split("||") {
        let named = prereleases_of(core, alternative);
        if named.is_empty() {
            continue;
        }
        // [`Version`] serves every ecosystem and takes `rc10` for more than
        // `rc2`. In npm and Cargo that is text, and less.
        let orders_agree = named.iter().all(|other| {
            Version::parse(&format!("{core}-{other}"))
                .is_some_and(|o| v.cmp(&o) == prerelease_order(tag, other))
        });
        if !orders_agree {
            in_doubt = true;
        } else if parse_range(ecosystem, alternative)?.contains(&v) {
            return Some(true);
        }
    }
    (!in_doubt).then_some(false)
}

/// The pre-releases of version `core` that a text names: `rc.1` for
/// `1.0.0-rc.1`.
fn prereleases_of<'r>(core: &str, text: &'r str) -> Vec<&'r str> {
    let start = format!("{core}-");
    text.match_indices(&start)
        // Not the end of a longer number.
        .filter(|(at, _)| !text[..*at].ends_with(|c: char| c.is_ascii_digit() || c == '.'))
        .map(|(at, _)| {
            let tag = &text[at + start.len()..];
            let end = tag.find(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '.' | '-'));
            &tag[..end.unwrap_or(tag.len())]
        })
        .collect()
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
