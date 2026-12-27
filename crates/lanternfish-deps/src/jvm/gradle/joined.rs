//! One row of what two readers say of a declaration: [`gradle_rows`], by which
//! projects have it and at which version, and [`Reached`], which also knows
//! the code that is not read and what the settings change.
//!
//! [`gradle_rows`]: super::super::gradle_rows
//! [`Reached`]: super::Reached

use std::collections::{HashMap, HashSet};

use super::super::gradle_rows::{Row, Shown};
use super::super::maven_coord;
use super::{Notation, Versioned};
use crate::model::{DiagCode, Scope};
use crate::version::Together;

/// A declaration: its script, and its first token.
pub(super) type Place = (String, usize);

/// What [`Reached`](super::Reached) says of a declaration of a project.
pub(super) struct Here<'a> {
    pub row: Row<'a>,
    /// Whether a filter or a condition may leave it out, and which of them.
    pub filtered: bool,
    pub by_what: &'static str,
    /// It stays with the script, as it is not read which projects it is for.
    pub is_kept: bool,
    /// The names of the projects may be others than those that are read, or
    /// there may be no project that the block runs for.
    pub is_loose: bool,
    /// It is for a project that the settings do not say in a way that is read.
    pub is_unread: bool,
    pub ns: Vec<(Notation, Scope)>,
    pub notes: Vec<(DiagCode, String)>,
}

/// Which projects have the declarations, as one of the readers says.
#[derive(Default)]
pub(super) struct Placed {
    /// Those that some project surely has.
    sure: HashSet<Place>,
    /// Those that some project may have.
    open: HashSet<Place>,
}

impl Placed {
    pub(super) fn add(&mut self, place: Place, is_sure: bool) {
        match is_sure {
            true => self.sure.insert(place),
            false => self.open.insert(place),
        };
    }

    /// Whether it is said of each project if it has the declaration.
    fn is_clear(&self, place: &Place) -> bool {
        self.sure.contains(place) && !self.open.contains(place)
    }

    fn has(&self, place: &Place) -> bool {
        self.sure.contains(place) || self.open.contains(place)
    }
}

/// The same for all the projects of a snapshot.
#[derive(Default)]
pub(super) struct Heres<'a> {
    /// By project.
    pub of: HashMap<usize, HashMap<Place, Here<'a>>>,
    /// Those that a condition surely leaves out of a project.
    pub not: HashSet<(usize, Place)>,
    pub placed: Placed,
}

impl<'a> Heres<'a> {
    pub(super) fn add(&mut self, i: usize, place: Place, here: Here<'a>) {
        self.placed.add(place.clone(), !here.filtered);
        self.of.entry(i).or_default().insert(place, here);
    }

    /// Whether it is known here which projects have the declaration of `row`, and
    /// that `i` is none of them, where the other reader leaves it open.
    pub(super) fn rules_out(&self, i: usize, row: &Row<'_>, place: &Place) -> bool {
        let has = self.of.get(&i).is_some_and(|of| of.contains_key(place));
        let is_none = self.not.contains(&(i, place.clone())) || self.placed.is_clear(place);
        (!row.is_known || row.sometimes) && !row.is_of_bare && !has && is_none
    }

    /// The rows of the project `i`, each with whether it may not have it.
    /// `rows`: those of the other reader, `placed` what that says of all
    /// projects, and `not` whether a condition leaves it out there. `is_read`: whether this one reads a declaration at all.
    pub(super) fn join(
        &mut self,
        i: usize,
        rows: Vec<Row<'a>>,
        placed: &Placed,
        not: impl Fn(&Place) -> bool,
        is_read: impl Fn(&Place) -> bool,
    ) -> Vec<(Row<'a>, Option<Here<'a>>, bool)> {
        let mut own = self.of.remove(&i).unwrap_or_default();
        let mut out = Vec::new();
        for row in rows {
            let place = (row.file.path.clone(), row.at);
            let here = own.remove(&place);
            let is_open = !row.is_known || row.sometimes;
            let may_not = match &here {
                Some(here) => {
                    let is_kept = row.is_kept && (!row.is_of_bare || here.is_unread);
                    let is_for_any = here.is_unread;
                    here.filtered && (is_open || is_kept || is_for_any || here.is_loose)
                }
                None if !is_read(&place) => is_open,
                // It is known which projects have it, and this is none of them.
                None if self.rules_out(i, &row, &place) => {
                    continue;
                }
                None => {
                    let is_said = self.placed.sure.contains(&place) || !self.placed.has(&place);
                    is_open || (is_said && !row.is_kept && !row.is_of_bare)
                }
            };
            out.push((row, here, may_not));
        }
        // What the other one has for no project, or does not know for which.
        let mut left: Vec<(Place, Here<'a>)> = own
            .into_iter()
            .filter(|(place, here)| {
                let elsewhere = match here.filtered {
                    true => placed.has(place) && (here.is_kept || !here.is_loose),
                    false => placed.is_clear(place) && !here.is_loose,
                };
                !elsewhere && !not(place)
            })
            .collect();
        left.sort_by(|a, b| a.0.cmp(&b.0));
        out.extend(left.into_iter().map(|(_, here)| {
            let may_not = here.filtered;
            (here.row.clone(), Some(here), may_not)
        }));
        out
    }
}

/// What the rows say in another way than the versions that a package has
/// together.
#[derive(Default)]
pub(super) struct Changed {
    /// By script and package.
    of: HashMap<(String, String), Vec<Change>>,
}

enum Change {
    /// It has another version.
    Version(String, String),
    /// It is not known which.
    Unknown,
    /// It need not be there.
    Maybe(String),
}

/// The packages of a row and the versions that are certain there, by the place of
/// the notation.
pub(super) fn versions(ns: &[(Shown, Scope)]) -> Vec<(usize, String, String)> {
    let all = ns.iter().enumerate().filter_map(|(k, (n, _))| match n {
        Shown::Coord {
            group,
            artifact,
            version: Some(v),
            ..
        } if v.reason.is_none() => Some((k, maven_coord(group, artifact).name, v.raw.clone())),
        _ => None,
    });
    all.collect()
}

impl Changed {
    /// `before`: what [`versions`] says of the row of `script` that has `ns` now.
    pub(super) fn add(
        &mut self,
        script: &str,
        before: Vec<(usize, String, String)>,
        ns: &[(Notation, Scope)],
        may_not: bool,
    ) {
        for (k, name, raw) in before {
            let Some((
                Notation::Coord {
                    version: Some(now), ..
                },
                _,
            )) = ns.get(k)
            else {
                continue;
            };
            let to = now.raw.clone();
            let mut all = Vec::new();
            match now.reason {
                Some(_) => all.push(Change::Unknown),
                None if raw != to => all.push(Change::Version(raw, to.clone())),
                None => {}
            }
            if may_not {
                all.push(Change::Maybe(to));
            }
            if !all.is_empty() {
                let of = self.of.entry((script.to_string(), name)).or_default();
                of.append(&mut all);
            }
        }
    }

    /// `together` as the rows have it.
    pub(super) fn of(&self, script: &str, name: &str, together: Vec<Together>) -> Vec<Together> {
        let key = (script.to_string(), name.to_string());
        let mut out = together;
        for change in self.of.get(&key).into_iter().flatten() {
            match change {
                Change::Unknown => return vec![Together::unknown()],
                Change::Version(from, to) => {
                    for one in &mut out {
                        let all = one.all.iter_mut().chain(&mut one.maybe);
                        for raw in all.filter(|raw| *raw == from) {
                            raw.clone_from(to);
                        }
                    }
                }
                Change::Maybe(raw) => {
                    for one in &mut out {
                        if let Some(k) = one.all.iter().position(|r| r == raw) {
                            let raw = one.all.remove(k);
                            one.maybe.push(raw);
                        }
                    }
                }
            }
        }
        out
    }
}

/// Whose version a row has.
#[derive(Clone, Copy)]
pub(super) struct By {
    /// That of the script itself, whatever project has it.
    pub the_script: bool,
    /// Whether it is known which project of which build has the row.
    pub is_placed: bool,
}

/// The notations of a row, and what is noted of it.
pub(super) fn notations(
    rows: Vec<(Notation, Scope)>,
    by: By,
    here: Vec<(Notation, Scope)>,
) -> Vec<(Notation, Scope)> {
    let is_read = |ns: &[(Notation, Scope)]| !ns.is_empty() && ns.iter().all(|(n, _)| n.is_named());
    if rows.is_empty() {
        return here;
    }
    // Of a bundle: what it names and is not there has a row too.
    let named = here.iter().filter(|(n, _)| n.is_named()).count();
    if is_read(&rows) && named == rows.len() && here.len() > named {
        let mut rows = rows.into_iter();
        let all = here.into_iter().filter_map(|(n, s)| match n.is_named() {
            true => rows.next().map(|(row, _)| (one(row, by, n), s)),
            false => Some((n, s)),
        });
        return all.collect();
    }
    match (is_read(&rows), is_read(&here)) {
        // What only one of the two reads is said by that one.
        (false, true) => here,
        (true, true) if rows.len() == here.len() => {
            let both = rows.into_iter().zip(here);
            // Which source sets are those of the tests is said here.
            both.map(|((row, _), (here, s))| (one(row, by, here), s))
                .collect()
        }
        _ => rows,
    }
}

fn one(row: Notation, by: By, here: Notation) -> Notation {
    match (row, here) {
        (
            Notation::Coord {
                group,
                artifact,
                version: Some(version),
                raw,
                coord_reason,
                source,
                unsure,
            },
            Notation::Coord {
                group: g,
                artifact: a,
                version: Some(other),
                ..
            },
        ) if group == g && artifact == a => Notation::Coord {
            group,
            artifact,
            version: Some(self::version(version, by, other)),
            raw,
            coord_reason,
            source,
            unsure,
        },
        (row, _) => row,
    }
}

/// The version of a row, where `here` is what [`Reached`](super::Reached) has.
/// Of two that are certain and differ, `here` has seen more of the build. Where
/// `here` has a doubt, the row is certain only when it has another value: then
/// it has read what the doubt is about. Else neither has, nor where the doubt can
/// be about which project it is.
pub(super) fn version(row: Versioned, by: By, here: Versioned) -> Versioned {
    // With what is said beside the version, as `strictly`.
    let is_rich = row.raw.contains('=');
    match (&row.reason, &here.reason) {
        (None, None) if is_rich || row.raw == here.raw || by.the_script => row,
        (None, None) => here,
        (Some(_), None) => here,
        (None, Some(why))
            if is_read_by_rows(why) || (by.is_placed && row.raw != here.raw && !is_own(why)) =>
        {
            row
        }
        (None, Some(_)) => here,
        (Some(_), Some(_)) => row,
    }
}

/// Whether the reason of a version is not about its value, or of a form that
/// only the rows read.
fn is_read_by_rows(why: &str) -> bool {
    why.strip_prefix("version needs evaluation: ") == Some(super::RICH_VERSION)
        || why.starts_with("whether ")
}

/// Whether it is about a name that every project has of its own, as `version`:
/// an extra property of that name is not what it stands for.
fn is_own(why: &str) -> bool {
    let form = why.strip_prefix("version needs evaluation: ").unwrap_or("");
    let name = form.split(' ').next().unwrap_or("");
    let name = name.trim_matches(|c| "${}".contains(c));
    let last = name.rsplit('.').next().unwrap_or("");
    let is_of_each =
        |name| matches!(name, "description" | "status") || super::given::FIXED.contains(&name);
    super::Part::of(last).is_some() || is_of_each(name.strip_prefix("project.").unwrap_or(name))
}

/// The notation of a row. `by_script`: the projects.
pub(super) fn notation(n: Shown, by_script: &HashMap<&str, usize>) -> Notation {
    match n {
        Shown::Coord {
            group,
            artifact,
            version,
            raw,
            coord_reason,
            source,
        } => Notation::Coord {
            group,
            artifact,
            version,
            raw,
            coord_reason,
            source,
            unsure: false,
        },
        Shown::Project { script, raw } => Notation::Project {
            target: script.and_then(|s| by_script.get(s.as_str()).copied()),
            raw,
            unsure: false,
        },
    }
}
