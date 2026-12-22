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
/// `None`: the text is no range that we understand, or no version.
pub(super) fn satisfies(ecosystem: Ecosystem, range: &str, version: &str) -> Option<bool> {
    let v = Version::parse(version)?;
    let inside = parse_range(ecosystem, range)?.contains(&v);
    // A pre-release satisfies only a range that names a pre-release of the
    // same version: `2.0.0-rc.1` is below 2 and still not in `^1`.
    let number = version.split('+').next().unwrap_or(version);
    let allowed = match number.split_once('-') {
        Some((core, _)) => range
            .match_indices(&format!("{core}-"))
            // Not the end of a longer number.
            .any(|(at, _)| !range[..at].ends_with(|c: char| c.is_ascii_digit() || c == '.')),
        None => true,
    };
    Some(inside && allowed)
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
