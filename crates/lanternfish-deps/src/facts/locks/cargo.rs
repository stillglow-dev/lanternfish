//! Reader for `Cargo.lock`: bytes to a [`LockGraph`].
//!
//! Every package, those of the workspace included, is a `[[package]]`, and
//! in old files one of them is `[root]`. An edge is stated as `name`,
//! `name version` or `name version (source)`: as much as the writing Cargo
//! needed to tell the target from the others. The file does not say what
//! kind of dependency an edge is, nor for which platform or feature.

pub mod join;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};

use super::{
    EdgeKind, EntrySource, LockCaps, LockDraft, LockEdge, LockEntry, LockFormat, LockGraph,
    LockReason, LockState, flag,
};
use crate::gomod_cargo::toml::{self, Table, Value};
use crate::model::{Ecosystem, name_error, normalize_name};
use crate::parser::Limits;

/// The table headers that Cargo writes. A file with another one is not
/// understood: a misspelt `[[package]]` would hide a package.
const HEADERS: [&str; 4] = ["[[package]]", "[root]", "[metadata]", "[[patch.unused]]"];

/// Read one lockfile. A version without a fixture in the tests is not read.
pub fn read(bytes: &[u8], limits: &Limits, caps: &LockCaps) -> LockGraph {
    read_beside(bytes, limits, caps, |_, _| ()).0
}

/// What the file states and a graph does not hold, because it is an address.
/// It lives as long as the text and is never stored.
struct Beside<'t> {
    /// `source` of each entry as written.
    sources: Vec<Option<&'t str>>,
    /// Whether the file states its version. One that does not leaves out
    /// the branch in a source when it is `master`.
    versioned: bool,
    /// The patches that nothing uses, by the name that is compared.
    unused: HashMap<String, Vec<Unused<'t>>>,
    /// The entries that need a package which has no entry, or of which it is
    /// not known what they need.
    gaps: HashSet<u32>,
}

/// A version of a crate that a patch gives and nothing uses.
struct Unused<'t> {
    version: &'t str,
    source: Option<&'t str>,
}

/// Read one lockfile and hand the graph to `then`, with what lies beside it
/// unless the entries are not read.
fn read_beside<R>(
    bytes: &[u8],
    limits: &Limits,
    caps: &LockCaps,
    then: impl FnOnce(&LockGraph, Option<&Beside<'_>>) -> R,
) -> (LockGraph, R) {
    let mut draft = LockDraft::new(LockFormat::Cargo, None);
    let top = tables(bytes, limits);
    let read = match &top {
        Ok(top) => read_tables(&mut draft, top, bytes.ends_with(b"\n"), caps),
        Err(why) => Err(*why),
    };
    match read {
        Ok(beside) => {
            let g = draft.read_to_end(caps);
            let known = g.status().entries_state() != LockState::NotRead;
            let r = then(&g, known.then_some(&beside));
            (g, r)
        }
        Err(why) => {
            let g = draft.stopped(why, caps);
            let r = then(&g, None);
            (g, r)
        }
    }
}

/// The file as tables, if it is one that Cargo can have written.
fn tables(bytes: &[u8], limits: &Limits) -> Result<Table, LockReason> {
    let text = std::str::from_utf8(bytes).map_err(|_| LockReason::NotUtf8)?;
    // An editor can put a byte order mark at the start. It is not content.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if has_control_character(text) || !headers_are_known(text) {
        return Err(LockReason::ParseError);
    }
    let top = toml::parse(text, limits.max_nesting).map_err(|e| {
        if e.depth {
            LockReason::DepthCap
        } else {
            LockReason::ParseError
        }
    })?;
    // Of a key given twice the TOML reader keeps the last. Cargo refuses
    // such a file, and what the first one said would be lost unseen.
    if assignments(text) != values(&top) {
        return Err(LockReason::ParseError);
    }
    Ok(top)
}

fn read_tables<'t>(
    draft: &mut LockDraft,
    top: &'t Table,
    line_ended: bool,
    caps: &LockCaps,
) -> Result<Beside<'t>, LockReason> {
    // Files of versions 1 and 2 do not state one, and Cargo takes no file
    // that states 1 or 2.
    let versioned = match top.get("version") {
        None => false,
        Some(Value::Scalar(v)) => {
            // Any word can stand here, and only a number is a version.
            draft.format_version = v.bytes().all(|c| c.is_ascii_digit()).then(|| v.clone());
            if !matches!(v.as_str(), "3" | "4") {
                return Err(LockReason::UnsupportedVersion);
            }
            true
        }
        Some(_) => return Err(LockReason::UnsupportedVersion),
    };
    // Cargo ends the file with a line break. The format has no closing mark,
    // so a file cut at the end of a line can pass for a whole one; the join
    // notices when a module's own entry or its dependencies are gone.
    if !line_ended {
        draft.skipped = 1;
        draft.losses.lose_entries(LockReason::LinesSkipped);
    }
    let tables = packages(top).ok_or(LockReason::ParseError)?;
    let (sources, gaps) = read_packages(draft, &tables, versioned, caps)?;
    Ok(Beside {
        sources,
        versioned,
        unused: unused_patches(top),
        gaps,
    })
}

/// The packages of `[[patch.unused]]`.
fn unused_patches(top: &Table) -> HashMap<String, Vec<Unused<'_>>> {
    let mut out: HashMap<String, Vec<Unused<'_>>> = HashMap::new();
    let all = top.table("patch").and_then(|p| p.array("unused"));
    for v in all.unwrap_or(&[]) {
        if let Value::Table(t) = v
            && let (Some(name), Some(version)) = (t.str("name"), t.str("version"))
        {
            let name = normalize_name(Ecosystem::Cargo, name);
            out.entry(name).or_default().push(Unused {
                version,
                source: t.str("source"),
            });
        }
    }
    out
}

/// Whether the text has a control character that TOML forbids: any but a tab
/// and the two line breaks. The TOML reader lets them pass, and does not take
/// a lone carriage return for the end of a comment, as an editor does.
fn has_control_character(text: &str) -> bool {
    let b = text.as_bytes();
    b.iter().enumerate().any(|(i, c)| match c {
        b'\t' | b'\n' => false,
        b'\r' => b.get(i + 1) != Some(&b'\n'),
        c => c.is_ascii_control(),
    })
}

/// Whether every table header is one of [`HEADERS`].
fn headers_are_known(text: &str) -> bool {
    text.lines()
        .map(str::trim)
        .filter(|l| l.starts_with('['))
        .all(|l| HEADERS.contains(&l.split('#').next().unwrap_or(l).trim_end()))
}

/// How many times the text gives a key a value: `=` outside strings and
/// comments. The text is known to be TOML.
fn assignments(text: &str) -> usize {
    let b = text.as_bytes();
    let mut found = 0;
    let mut at = 0;
    while let Some(&c) = b.get(at) {
        match c {
            b'=' => found += 1,
            b'#' => {
                while b.get(at).is_some_and(|c| *c != b'\n') {
                    at += 1;
                }
                continue;
            }
            b'"' | b'\'' => {
                at = after_string(b, at, c);
                continue;
            }
            _ => {}
        }
        at += 1;
    }
    found
}

/// Where the string that starts at `at` with `quote` ends.
fn after_string(b: &[u8], mut at: usize, quote: u8) -> usize {
    let triple = [quote; 3];
    let is_triple = |at: usize| b.get(at..at + 3) == Some(&triple[..]);
    let long = is_triple(at);
    at += if long { 3 } else { 1 };
    while let Some(&c) = b.get(at) {
        if c == b'\\' && quote == b'"' {
            at += 2;
        } else if long && is_triple(at) {
            // Up to two more quotes belong to the text.
            let more = b[at + 3..].iter().take(2).take_while(|c| **c == quote);
            return at + 3 + more.count();
        } else if !long && c == quote {
            return at + 1;
        } else {
            at += 1;
        }
    }
    at
}

/// How many values the tables hold. An inline table counts as less than the
/// `=` it takes; Cargo writes none in a lockfile.
fn values(t: &Table) -> usize {
    t.entries()
        .iter()
        .map(|e| match &e.value {
            Value::Table(t) => values(t),
            Value::Array(a) if !a.is_empty() && a.iter().all(|v| matches!(v, Value::Table(_))) => a
                .iter()
                .map(|v| match v {
                    Value::Table(t) => values(t),
                    _ => 0,
                })
                .sum(),
            _ => 1,
        })
        .sum()
}

/// The tables of all packages in file order. `None`: there is none, which
/// is no lockfile (or a cut one), or something else has the name.
fn packages(top: &Table) -> Option<Vec<&Table>> {
    let mut tables = Vec::new();
    match top.get("package") {
        None => {}
        Some(Value::Array(a)) => {
            for v in a {
                match v {
                    Value::Table(t) => tables.push(t),
                    _ => return None,
                }
            }
        }
        Some(_) => return None,
    }
    match top.get("root") {
        None => {}
        Some(Value::Table(root)) => {
            let at = tables.partition_point(|t| t.line < root.line);
            tables.insert(at, root);
        }
        Some(_) => return None,
    }
    (!tables.is_empty()).then_some(tables)
}

/// A field that is text. The outer `None`: it is something else.
fn text<'t>(t: &'t Table, key: &str) -> Option<Option<&'t str>> {
    match t.get(key) {
        None => Some(None),
        Some(Value::Str(s)) => Some(Some(s)),
        Some(_) => None,
    }
}

fn source_of(source: Option<&str>) -> Option<EntrySource> {
    let Some(source) = source else {
        return Some(EntrySource::Local);
    };
    match source.split_once('+')?.0 {
        "registry" | "sparse" => Some(EntrySource::Registry),
        "git" => Some(EntrySource::Git),
        "path" => Some(EntrySource::Local),
        _ => None,
    }
}

/// A source as references compare it: without the commit, which only an
/// entry states. Files without a version field also leave out the branch in
/// a reference when it is `master`.
fn comparable(source: &str, versioned: bool) -> &str {
    let source = source.split('#').next().unwrap_or(source);
    if versioned {
        source
    } else {
        source.strip_suffix("?branch=master").unwrap_or(source)
    }
}

/// `name`, `name version` or `name version (source)`.
struct Reference<'t> {
    name: &'t str,
    version: Option<&'t str>,
    source: Option<&'t str>,
}

impl<'t> Reference<'t> {
    fn parse(text: &'t str, versioned: bool) -> Option<Self> {
        let mut parts = text.splitn(3, ' ');
        let name = parts.next().filter(|n| !n.is_empty())?;
        let version = parts.next();
        let source = match parts.next() {
            None => None,
            Some(s) => Some(comparable(
                s.strip_prefix('(')?.strip_suffix(')')?,
                versioned,
            )),
        };
        Some(Reference {
            name,
            version,
            source,
        })
    }
}

/// A package as a reference can name it.
struct Named<'t> {
    source: Option<&'t str>,
    /// `None`: it was skipped.
    entry: Option<u32>,
}

/// Packages of one name and version.
type Same<'t> = Vec<Named<'t>>;

/// Packages by name and then by version, both as written: Cargo compares
/// them so, and `a_b` and `a-b` are two packages.
#[derive(Default)]
struct Index<'t> {
    by_name: HashMap<&'t str, HashMap<&'t str, Same<'t>>>,
}

/// What a reference leads to.
enum Target {
    Entry(u32),
    /// A package that was skipped.
    Skipped,
    Nothing,
}

impl<'t> Index<'t> {
    /// The one package that Cargo takes for a reference.
    fn find(&self, r: &Reference<'_>, caps: &LockCaps) -> Target {
        let Some(versions) = self.by_name.get(r.name) else {
            return Target::Nothing;
        };
        let same = match r.version {
            Some(v) => versions.get(v),
            None if versions.len() == 1 => versions.values().next(),
            None => None,
        };
        let Some(same) = same.filter(|s| s.len() <= caps.candidates) else {
            return Target::Nothing;
        };
        let mut fits = same.iter().filter(|p| p.source == r.source);
        let found = match (fits.next(), fits.next()) {
            (Some(p), None) => p,
            (None, _) if r.source.is_none() && same.len() == 1 => &same[0],
            _ => return Target::Nothing,
        };
        found.entry.map_or(Target::Skipped, Target::Entry)
    }
}

/// The entry of a package's table, or `None` if it is broken.
fn entry(t: &Table, caps: &LockCaps) -> Option<LockEntry> {
    let name = normalize_name(Ecosystem::Cargo, text(t, "name")??);
    if name_error(Ecosystem::Cargo, &name).is_some() {
        return None;
    }
    let version = text(t, "version")??;
    let is_version = !version.is_empty()
        && version.len() <= caps.version_bytes
        && version
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'+'));
    if !is_version {
        return None;
    }
    Some(LockEntry {
        name,
        version: version.to_string(),
        source: source_of(text(t, "source")?)?,
        // Only that it is replaced. The file has no word on development or
        // optional packages.
        flags: text(t, "replace")?.map(|_| flag::REPLACED),
        // The line of the name, as for the direct dependencies.
        line: t.entry("name").map(|e| e.line),
    })
}

/// Read the packages, and give the source of each entry and
/// [`Beside::gaps`].
fn read_packages<'t>(
    draft: &mut LockDraft,
    tables: &[&'t Table],
    versioned: bool,
    caps: &LockCaps,
) -> Result<(Vec<Option<&'t str>>, HashSet<u32>), LockReason> {
    let mut index = Index::default();
    let mut twice: HashSet<(&str, &str, Option<&str>)> = HashSet::new();
    // The table of each entry.
    let mut kept: Vec<&'t Table> = Vec::new();
    for t in tables {
        let made = entry(t, caps);
        let n = match made {
            Some(e) => {
                if draft.entries.len() >= caps.entries {
                    return Err(LockReason::EntryCap);
                }
                draft.entries.push(e);
                kept.push(t);
                Some(draft.entries.len() as u32 - 1)
            }
            None => {
                draft.skipped = draft.skipped.saturating_add(1);
                draft.losses.lose_entries(LockReason::LinesSkipped);
                None
            }
        };
        // A skipped one keeps its place, so that a reference to it does not
        // seem to mean another package of that name.
        if let Some(name) = t.str("name") {
            let version = t.str("version").unwrap_or("");
            let source = t.str("source");
            if n.is_some() && !twice.insert((name, version, source)) {
                // Cargo refuses the file.
                return Err(LockReason::ParseError);
            }
            index
                .by_name
                .entry(name)
                .or_default()
                .entry(version)
                .or_default()
                .push(Named {
                    source: source.map(|s| comparable(s, versioned)),
                    entry: n,
                });
        }
    }

    // What takes the place of a replaced entry.
    let mut replacements: HashMap<u32, Option<u32>> = HashMap::new();
    for (n, t) in kept.iter().enumerate() {
        if let Some(by) = t.str("replace") {
            let target = Reference::parse(by, versioned).map(|r| index.find(&r, caps));
            let to = match target {
                Some(Target::Entry(to)) => Some(to),
                _ => None,
            };
            replacements.insert(n as u32, to);
        }
    }

    let mut gaps: HashSet<u32> = HashSet::new();
    let mut lost_lines = 0u64;
    let mut dangling = 0u64;
    let mut over_cap = false;
    for (n, t) in kept.iter().enumerate() {
        let parent = n as u32;
        let references = match t.get("dependencies") {
            None => continue,
            // A replaced package has none, so these mean something else.
            Some(Value::Array(a)) if !replacements.contains_key(&parent) => a,
            Some(_) => {
                lost_lines += 1;
                gaps.insert(parent);
                continue;
            }
        };
        for v in references {
            let reference = match v {
                Value::Str(s) => Reference::parse(s, versioned),
                _ => None,
            };
            let Some(r) = reference else {
                lost_lines += 1;
                gaps.insert(parent);
                continue;
            };
            let child = match index.find(&r, caps) {
                Target::Skipped => {
                    gaps.insert(parent);
                    continue;
                }
                Target::Nothing => None,
                Target::Entry(to) => match replacements.get(&to) {
                    None => Some(to),
                    // One step: Cargo does not replace a replacement.
                    Some(by) => by.filter(|by| !replacements.contains_key(by)),
                },
            };
            match child {
                None => {
                    dangling += 1;
                    gaps.insert(parent);
                    if !index.by_name.contains_key(r.name) {
                        // The file lacks a package.
                        draft.losses.lose_entries(LockReason::Dangling);
                    }
                }
                // Past the cap no edge is kept, but the rest is still
                // searched for packages that the file lacks.
                Some(_) if over_cap => {}
                Some(child) => {
                    draft.edges.push(LockEdge {
                        child,
                        parent,
                        kind: EdgeKind::NotStated,
                        one_of: false,
                    });
                    over_cap = draft.edges.len() > caps.edges;
                }
            }
        }
    }
    if over_cap {
        draft.losses.lose_edges(LockReason::EdgeCap);
    }
    if lost_lines > 0 {
        draft.skipped = draft.skipped.saturating_add(lost_lines);
        draft.losses.lose_edges(LockReason::LinesSkipped);
    }
    if dangling > 0 {
        draft.dangling = dangling;
        draft.losses.lose_edges(LockReason::Dangling);
    }
    Ok((kept.iter().map(|t| t.str("source")).collect(), gaps))
}
