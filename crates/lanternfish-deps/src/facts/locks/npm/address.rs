//! What the address of an entry says. An address can be long and many
//! dependencies can lead to one entry, so each is worked out once.
//!
//! npm installs what is at the address, whatever version the entry states. A
//! registry writes name and version into its addresses, so they can be held to
//! the entry. An address can hold credentials: it is only compared.

use std::borrow::Cow;
use std::cell::OnceCell;

use super::super::EntrySource;
use super::semver;
use crate::js::{Spec, classify_spec};
use crate::model::canonical_git_url;

#[cfg(test)]
thread_local! {
    /// The bytes of addresses that were gone through.
    pub(in super::super) static BYTES_READ: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Note that a text is gone through, for the tests.
fn note(_text: &str) {
    #[cfg(test)]
    BYTES_READ.with(|n| n.set(n.get() + _text.len()));
}

/// Whether an address names the package and the version of its entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Tells {
    Same,
    /// Another package or another version.
    Another,
    /// It has no form that is known.
    Nothing,
}

/// The address that an entry was fetched from.
#[derive(Debug)]
pub(super) struct Address<'t> {
    pub(super) text: Option<&'t str>,
    /// Without its `#...`.
    pub(super) bare: Option<&'t str>,
    /// Of a package that is not from a registry [`Tells::Same`]: there is
    /// nothing else to hold it to.
    pub(super) tells: Tells,
    /// The checksum of a package of a registry. npm takes what has it from its
    /// cache, whatever name and version the entry has.
    pub(super) checksum: Option<&'t str>,
    /// Whether the version is in it, as in those of registries. If not the
    /// version can have been changed by hand. npm then takes the package for
    /// the one that it was, and leaves it.
    pub(super) has_version: bool,
    repository: OnceCell<Repository<'t>>,
}

impl<'t> Address<'t> {
    /// `name` as written: `JSONStream` and `jsonstream` are two packages.
    /// `checksum`: the `integrity` of the entry.
    pub(super) fn of(
        text: Option<&'t str>,
        checksum: Option<&'t str>,
        source: EntrySource,
        name: &str,
        version: &str,
    ) -> Self {
        let checksum = checksum.filter(|c| !c.trim().is_empty() && source == EntrySource::Registry);
        let tells = match text {
            Some(text) if source == EntrySource::Registry => tells(text, name, version),
            _ => Tells::Same,
        };
        Address {
            text,
            bare: text.map(without_fragment),
            tells,
            checksum,
            has_version: text.is_none_or(|text| {
                note(text);
                text.contains(version)
            }),
            repository: OnceCell::new(),
        }
    }

    /// The repository that it leads to.
    pub(super) fn repository(&self) -> Option<&Repository<'t>> {
        let text = self.text?;
        Some(self.repository.get_or_init(|| Repository::of(text)))
    }
}

/// An address without its `#...`.
pub(super) fn without_fragment(address: &str) -> &str {
    note(address);
    address.split('#').next().unwrap_or(address)
}

/// What an address says of a package. These forms are known, after whatever a
/// mirror or a private registry has in front:
///
/// | | |
/// |---|---|
/// | npm and most others | `<name>/-/<base>-<version>.tgz` |
/// | GitLab, Google | `@scope/<base>/-/@scope/<base>-<version>.tgz` |
/// | Gitea | `<name>/-/<version>/<base>-<version>.tgz` |
/// | cnpm | `<name>/download/<base>-<version>.tgz`, also with the scope |
/// | GitHub | `download/<name>/<version>/<hash>` |
/// | JSR | `<name>/<version>.tgz` |
fn tells(address: &str, name: &str, version: &str) -> Tells {
    let address = without_fragment(address);
    let rest = ["https://", "http://"]
        .iter()
        .find_map(|s| address.strip_prefix(s));
    let Some((_, path)) = rest.and_then(|rest| rest.split_once('/')) else {
        return Tells::Nothing;
    };
    let path = decoded(path.split('?').next().unwrap_or(path));
    // From the end: no form has more parts.
    let last: Vec<&str> = path.rsplit('/').take(8).collect();
    let (scope, base) = match name.split_once('/') {
        Some((scope, base)) => (Some(scope), base),
        None => (None, name),
    };
    let file = format!("{base}-{version}.tgz");
    let short = format!("{version}.tgz");
    let file = file.as_str();
    // Each from the end as well, up to the name.
    let mut forms: Vec<Vec<&str>> = vec![
        vec![file, "-"],
        vec![file, version, "-"],
        vec![file, "download"],
        vec![&short],
    ];
    if let Some(scope) = scope {
        forms.push(vec![file, scope, "-"]);
        forms.push(vec![file, scope, "download"]);
    }
    // Whether the name stands here. One without a scope has none before it.
    let is_name = |at: usize| {
        last.get(at) == Some(&base)
            && match (scope, last.get(at + 1)) {
                (Some(scope), before) => before == Some(&scope),
                (None, before) => before.is_none_or(|b| !b.starts_with('@')),
            }
    };
    let is_same = |form: &Vec<&str>| last.starts_with(form) && is_name(form.len());
    let is_download = |parts: usize| last.get(2 + parts) == Some(&"download");
    let parts = 1 + usize::from(scope.is_some());
    let by_hash = last.get(1) == Some(&version) && is_name(2) && is_download(parts);
    if by_hash || forms.iter().any(is_same) {
        return Tells::Same;
    }
    // One of the forms, with something else in it.
    let has_mark = [1, 2].iter().any(|at| last.get(*at) == Some(&"-"));
    let has_version = last[0].strip_suffix(".tgz").is_some_and(|stem| {
        let mut ends = stem.match_indices('-').take(MAX_HYPHENS);
        ends.any(|(at, _)| is_version(&stem[at + 1..]))
    });
    let is_hashed =
        (is_download(1) || is_download(2)) && last.get(1).is_some_and(|v| is_version(v));
    match (has_mark && has_version) || is_hashed {
        true => Tells::Another,
        false => Tells::Nothing,
    }
}

/// The hyphens in the name of a file up to which a version is looked for.
const MAX_HYPHENS: usize = 32;

fn is_version(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_digit()) && semver::Version::parse(text).is_some()
}

/// A path with `%40` and the like written out.
fn decoded(path: &str) -> Cow<'_, str> {
    if !path.contains('%') {
        return Cow::Borrowed(path);
    }
    let mut out: Vec<u8> = Vec::with_capacity(path.len());
    let mut rest = path.as_bytes();
    while let Some((first, after)) = rest.split_first() {
        let byte = match (first, after) {
            (b'%', [a, b, ..]) => match ((*a as char).to_digit(16), (*b as char).to_digit(16)) {
                (Some(a), Some(b)) => Some((a * 16 + b) as u8),
                _ => None,
            },
            _ => None,
        };
        out.push(byte.unwrap_or(*first));
        rest = if byte.is_some() { &after[2..] } else { after };
    }
    Cow::Owned(String::from_utf8_lossy(&out).into_owned())
}

/// The repository that a git address leads to.
#[derive(Debug)]
pub(super) struct Repository<'t> {
    bare: &'t str,
    /// The general form, which leaves out the port.
    place: Option<String>,
    has_port: bool,
    /// What follows the `#`.
    pub(super) at: Option<&'t str>,
}

impl<'t> Repository<'t> {
    pub(super) fn of(text: &'t str) -> Self {
        let bare = without_fragment(text);
        let rest = bare.split_once("://").map_or(bare, |(_, r)| r);
        let host = rest.split('/').next().unwrap_or(rest);
        let has_port = host
            .rsplit_once(':')
            .is_some_and(|(_, p)| !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()));
        Repository {
            bare,
            place: match classify_spec(bare) {
                Spec::Git(place) => Some(place),
                Spec::Url(url) => Some(canonical_git_url(url)),
                _ => None,
            },
            has_port,
            at: text.split_once('#').map(|(_, at)| at),
        }
    }

    /// Whether two are one repository, whatever follows a `#`. npm writes
    /// `owner/name` out as `github:owner/name`, and adds a `.git`.
    pub(super) fn is_same(&self, other: &Repository<'_>) -> bool {
        self.bare == other.bare
            || (self.place.is_some()
                && self.place == other.place
                && !self.has_port
                && !other.has_port)
    }
}
