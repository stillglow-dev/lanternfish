//! The members of a workspace (npm, pnpm, Cargo, uv) that have no manifest
//! where the workspace expects one.
//!
//! A member can be named and not be in the tree, or be a symbolic link, or
//! be below a folder that is one (links are not followed). What it declares
//! has no row then, so the manifest of the workspace is noted.
//!
//! The names, the patterns and the links are repository content. Names are
//! looked up; a pattern has to be compared with a link, so only the first
//! [`MAX_PATTERNS`] of a workspace are, and a link is only compared with the
//! workspaces above it.

use std::collections::{HashMap, HashSet};

use crate::globs::{names_below, names_path};
use crate::model::not_in_full;
use crate::parser::{dirname, ups};
use crate::work::step;

/// Most patterns of one workspace that are compared with the links below it.
pub(crate) const MAX_PATTERNS: usize = 64;
/// Most folders with a workspace or a manifest above one link that the link
/// is compared with. A workspace further up is noted.
const MAX_ABOVE: usize = 32;
/// Most names that one `{a,b}` pattern stands for.
const MAX_ALTERNATIVES: usize = 64;

/// How a workspace selects its members.
#[derive(Debug, Default)]
pub(crate) struct Members {
    /// Names without a wildcard, and the place of the last entry with each.
    names: HashMap<String, usize>,
    /// `(place, taken out with "!", pattern)`.
    patterns: Vec<(usize, bool, String)>,
    /// A pattern was left out of `patterns`.
    more: bool,
    /// A pattern can name a member in a way that is not read.
    unread: bool,
}

impl Members {
    /// From the entries as they are written. `braces`: `{a,b}` stands for two
    /// entries (npm, yarn, pnpm).
    pub(crate) fn new<'e>(entries: impl IntoIterator<Item = &'e str>, braces: bool) -> Self {
        let mut out = Members::default();
        for (i, e) in entries.into_iter().enumerate() {
            let e = e.trim();
            let (no, e) = match e.strip_prefix('!') {
                Some(e) => (true, e),
                None => (false, e),
            };
            if !(braces && e.contains('{')) {
                out.add(i, no, e);
                continue;
            }
            match alternatives(e) {
                Some(all) => all.iter().for_each(|e| out.add(i, no, e)),
                None => out.unread |= !no,
            }
        }
        out
    }

    fn add(&mut self, place: usize, no: bool, entry: &str) {
        step(1);
        let mut e = entry;
        while let Some(r) = e.strip_prefix("./") {
            e = r;
        }
        let e = e.strip_suffix("/package.json").unwrap_or(e);
        let e = e.trim_end_matches('/');
        if e.is_empty() || e == "." {
            return;
        }
        if !no && !e.contains(['*', '?', '[']) {
            let name = crate::jvm::normalize_path(e).unwrap_or_else(|| e.to_string());
            self.names.insert(name, place);
            return;
        }
        // Too long to be compared, or with a class of characters.
        let odd = e.len() > 1024 || e.split('/').count() > 64 || e.contains('[');
        if odd || self.patterns.len() >= MAX_PATTERNS {
            self.more |= !no;
        } else {
            self.patterns.push((place, no, e.to_string()));
        }
    }

    /// Whether the last entry that has `rel` takes it in.
    fn takes(&self, rel: &str) -> bool {
        let mut last = self.names.get(rel).map(|&i| (i, false));
        for (i, no, p) in &self.patterns {
            if last.is_none_or(|(l, _)| *i >= l) && names_path(p, rel) {
                last = Some((*i, *no));
            }
        }
        last.is_some_and(|(_, no)| !no)
    }

    /// Whether a pattern can take in something below `rel`.
    fn reaches(&self, rel: &str) -> bool {
        self.patterns
            .iter()
            .any(|(_, no, p)| !no && names_below(p, rel))
    }
}

/// What `{a,b}` in `e` stands for. `None` when it is too much, or written in
/// another way (`{1..3}`).
fn alternatives(e: &str) -> Option<Vec<String>> {
    let mut done = Vec::new();
    let mut open = vec![e.to_string()];
    while let Some(e) = open.pop() {
        step(1);
        // The innermost pair: the first `}` and the `{` before it.
        let Some(close) = e.find('}') else {
            if e.contains('{') {
                return None;
            }
            done.push(e);
            continue;
        };
        let start = e.get(..close)?.rfind('{')?;
        let inner = e.get(start + 1..close)?;
        if !inner.contains(',')
            || done.len() + open.len() + inner.split(',').count() > MAX_ALTERNATIVES
        {
            return None;
        }
        let (before, after) = (e.get(..start)?, e.get(close + 1..)?);
        open.extend(inner.split(',').map(|x| format!("{before}{x}{after}")));
    }
    Some(done)
}

/// One workspace: the folder of its manifest, and its members.
#[derive(Debug)]
pub(crate) struct Workspace<'a> {
    pub(crate) dir: &'a str,
    pub(crate) members: Members,
    /// Paths it leaves out with all below them (`""`: everything), unless a
    /// name takes one in, itself or by a folder above it (`exclude` of Cargo).
    pub(crate) exclude: HashSet<String>,
}

impl Workspace<'_> {
    fn excludes(&self, rel: &str) -> bool {
        !self.exclude.is_empty()
            && !ups(rel).any(|d| self.members.names.contains_key(d))
            && ups(rel).any(|d| self.exclude.contains(d))
    }
}

/// For each of `workspaces`, the note on it, if it has a member without a
/// manifest. `have`: the folders that have one. `nearest`: a link belongs to
/// the nearest folder with a manifest and to no workspace above that (npm).
pub(crate) fn notes(
    workspaces: &[Workspace<'_>],
    links: &[String],
    have: &HashSet<&str>,
    nearest: bool,
) -> Vec<Option<&'static str>> {
    let linked: HashSet<&str> = links.iter().map(String::as_str).collect();
    let mut out: Vec<Option<&'static str>> = workspaces
        .iter()
        .map(|w| {
            let mut below_link = false;
            let gone = w.members.names.keys().any(|name| {
                step(1);
                let dir = crate::jvm::join(w.dir, name);
                let gone = !dir.as_deref().is_some_and(|d| have.contains(d))
                    && (w.members.patterns.iter().all(|(_, no, _)| !no) || w.members.takes(name));
                // One link is as good as many: the search ends there.
                below_link = gone
                    && !linked.is_empty()
                    && dir.is_some_and(|d| ups(&d).take(MAX_ABOVE).any(|d| linked.contains(d)));
                gone
            });
            if below_link {
                Some(not_in_full::LINK)
            } else if gone {
                Some(not_in_full::MEMBER)
            } else {
                w.members.unread.then_some(not_in_full::MEMBERS)
            }
        })
        .collect();
    let mut at: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, w) in workspaces.iter().enumerate() {
        at.entry(w.dir).or_default().push(i);
    }
    if at.is_empty() {
        return out;
    }
    // A folder is looked at once, however many links are in it or below.
    let mut above = Above::default();
    // The folders of the workspaces that are over the cap for some link.
    let mut far: HashSet<&str> = HashSet::new();
    for l in links {
        let mut next = above.find(dirname(l), &at, have);
        let mut seen = 0usize;
        while let Some(d) = next {
            let folder = at.get(d).map(Vec::as_slice).unwrap_or(&[]);
            seen += folder.len().max(1);
            if seen > MAX_ABOVE {
                far.insert(d);
                break;
            }
            for &i in folder {
                step(1);
                let (Some(w), Some(note)) = (workspaces.get(i), out.get_mut(i)) else {
                    continue;
                };
                let rel = l.strip_prefix(d).unwrap_or(l).trim_start_matches('/');
                if *note == Some(not_in_full::LINK) || w.excludes(rel) {
                    continue;
                }
                if w.members.takes(rel) || w.members.reaches(rel) {
                    *note = Some(not_in_full::LINK);
                } else if w.members.more {
                    note.get_or_insert(not_in_full::MEMBERS);
                }
            }
            if (nearest && have.contains(d)) || d.is_empty() {
                break;
            }
            next = above.find(dirname(d), &at, have);
        }
    }
    // Each of those, and all above it, may have the link as a member.
    let mut told: HashSet<&str> = HashSet::new();
    for d in far {
        let mut next = Some(d);
        while let Some(d) = next.filter(|d| told.insert(d)) {
            for &i in at.get(d).into_iter().flatten() {
                step(1);
                if let Some(note) = out.get_mut(i) {
                    note.get_or_insert(not_in_full::MEMBERS);
                }
            }
            if (nearest && have.contains(d)) || d.is_empty() {
                break;
            }
            next = above.find(dirname(d), &at, have);
        }
    }
    out
}

/// Whether a member of the workspace with this note can be a link: what it
/// declares is not known then.
pub(crate) fn may_be_linked(note: Option<&str>, links: &[String]) -> bool {
    match note {
        Some(not_in_full::LINK) => true,
        // Not compared with the links.
        Some(not_in_full::MEMBERS) => !links.is_empty(),
        _ => false,
    }
}

/// Finds the nearest folder, at or above another, that has a workspace or a
/// manifest, and keeps what it found for every folder on the way.
#[derive(Default)]
struct Above<'d> {
    found: HashMap<&'d str, Option<&'d str>>,
}

impl<'d> Above<'d> {
    fn find(
        &mut self,
        dir: &'d str,
        at: &HashMap<&str, Vec<usize>>,
        have: &HashSet<&str>,
    ) -> Option<&'d str> {
        let mut way = Vec::new();
        let mut hit = None;
        for d in ups(dir) {
            if let Some(f) = self.found.get(d) {
                hit = *f;
                break;
            }
            way.push(d);
            if at.contains_key(d) || have.contains(d) {
                hit = Some(d);
                break;
            }
        }
        self.found.extend(way.into_iter().map(|d| (d, hit)));
        hit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::steps_of;

    fn note(entries: &[&str], links: &[&str], have: &[&str]) -> Option<&'static str> {
        let w = Workspace {
            dir: "",
            members: Members::new(entries.iter().copied(), true),
            exclude: HashSet::new(),
        };
        let links: Vec<String> = links.iter().map(|l| (*l).to_string()).collect();
        notes(&[w], &links, &have.iter().copied().collect(), true).remove(0)
    }

    #[test]
    fn a_member_without_a_manifest_is_found() {
        const GONE: Option<&str> = Some(not_in_full::MEMBER);
        const LINK: Option<&str> = Some(not_in_full::LINK);
        const MORE: Option<&str> = Some(not_in_full::MEMBERS);
        for (entries, links, have, want) in [
            (&["a"][..], &[][..], &["a"][..], None),
            (&["a", "./b/"], &[], &["a"], GONE),
            (&["../a"], &[], &[""], GONE),
            (&["p/{a,b}"], &[], &["p/a", "p/b"], None),
            (&["p/{a,b}"], &[], &["p/a"], GONE),
            (&["{p,q/{r,s}}/a"], &[], &["p/a", "q/r/a"], GONE),
            (&["{p,q/{r,s}}/a"], &[], &["p/a", "q/r/a", "q/s/a"], None),
            (&["p/{1..3}"], &[], &["p/1"], MORE),
            (&["a", "!a"], &[], &[], None),
            (&["!a", "a"], &[], &[], GONE),
            (&["p/*"], &["p/a"], &["p/b"], LINK),
            (&["p/*", "!p/a"], &["p/a"], &["p/b"], None),
            (&["p/{x,y}*"], &["p/ya"], &[], LINK),
            // The folder of the members, and a folder above it.
            (&["p/*"], &["p"], &[], LINK),
            (&["p/q/*"], &["p"], &[], LINK),
            (&["p/q/*"], &["p/r"], &[], None),
            (&["p/**"], &["p"], &[], LINK),
            (&["p/*"], &["docs/latest", "p/b/README"], &["p/b"], None),
            // A class of characters is not read.
            (&["p/[ab]"], &["p/a"], &[], MORE),
            (&["p/[ab]"], &[], &[], None),
        ] {
            assert_eq!(note(entries, links, have), want, "{entries:?} {links:?}");
        }
    }

    #[test]
    fn a_link_counts_for_the_workspaces_above_it() {
        let w = |dir| Workspace {
            dir,
            members: Members::new(["*/*"], true),
            exclude: HashSet::from(["x".to_string()]),
        };
        let run = |link: &str, nearest: bool| -> Vec<bool> {
            let have = HashSet::from(["", "n"]);
            notes(&[w(""), w("n")], &[link.to_string()], &have, nearest)
                .iter()
                .map(Option::is_some)
                .collect()
        };
        assert_eq!(run("n/a/b", true), [false, true]);
        assert_eq!(run("n/a", true), [false, true]);
        assert_eq!(run("n/a", false), [true, true]);
        assert_eq!(run("m/a", true), [true, false]);
        assert_eq!(run("x/a", true), [false, false]);
        assert_eq!(run("node/x", true), [true, false]);
    }

    /// Twice the names, patterns, links and workspaces is about twice the
    /// work, and not four times.
    #[test]
    fn the_work_grows_with_the_input() {
        let steps = |n: usize| {
            let dirs: Vec<String> = (0..n).map(|i| format!("w{i}")).collect();
            let entries: Vec<String> = (0..n)
                .flat_map(|i| {
                    [
                        format!("a{i}"),
                        format!("p{i}/*"),
                        format!("q/{{x{i},y{i}}}"),
                    ]
                })
                .collect();
            let links: Vec<String> = (0..n)
                .flat_map(|i| [format!("l/{i}"), format!("w{i}/x/{i}")])
                .collect();
            let have: HashSet<&str> = entries.iter().map(String::as_str).collect();
            steps_of(|| {
                let mut all: Vec<Workspace<'_>> = dirs
                    .iter()
                    .map(|d| Workspace {
                        dir: d,
                        members: Members::new(["p/*"], true),
                        exclude: HashSet::new(),
                    })
                    .collect();
                all.push(Workspace {
                    dir: "",
                    members: Members::new(entries.iter().map(String::as_str), true),
                    exclude: HashSet::new(),
                });
                assert_eq!(notes(&all, &links, &have, false).len(), n + 1);
            })
        };
        let (one, two) = (steps(1000), steps(2000));
        assert!(one > 1000 && two < one * 5 / 2, "{one} {two}");
    }

    /// Workspaces in each other, with many links in the last: each link is
    /// compared with the nearest ones, and the others are noted.
    #[test]
    fn a_link_far_below_a_workspace_is_disclosed() {
        let run = |n: usize, links: usize| {
            let dirs: Vec<String> = (0..n).map(|i| vec!["d"; i].join("/")).collect();
            let links: Vec<String> = (0..links)
                .map(|i| format!("{}/l{i}", vec!["d"; n].join("/")))
                .collect();
            let mut out = Vec::new();
            let steps = steps_of(|| {
                let all: Vec<Workspace<'_>> = dirs
                    .iter()
                    .map(|d| Workspace {
                        dir: d,
                        members: Members::new(["x/*"], true),
                        exclude: HashSet::new(),
                    })
                    .collect();
                out = notes(&all, &links, &HashSet::new(), false);
            });
            (out, steps)
        };
        assert!(run(MAX_ABOVE, 3).0.iter().all(Option::is_none));
        let (out, _) = run(MAX_ABOVE + 5, 3);
        let far = out.iter().filter(|n| **n == Some(not_in_full::MEMBERS));
        assert_eq!(far.count(), 5);
        assert!(out[..5].iter().all(Option::is_some));
        let ((_, one), (_, two)) = (run(400, 400), run(800, 800));
        assert!(two < one * 5 / 2, "{one} {two}");
    }

    /// A pattern over the cap is not compared, and that is said.
    #[test]
    fn patterns_over_the_cap_are_disclosed() {
        let of = |n: usize| -> Option<&'static str> {
            let entries: Vec<String> = (0..n).map(|i| format!("p{i}/*")).collect();
            let entries: Vec<&str> = entries.iter().map(String::as_str).collect();
            note(&entries, &["l"], &[])
        };
        assert_eq!(of(MAX_PATTERNS), None);
        assert_eq!(of(MAX_PATTERNS + 1), Some(not_in_full::MEMBERS));
        let long = format!("p/{{{}}}", vec!["a"; MAX_ALTERNATIVES + 1].join(","));
        assert_eq!(note(&[&long], &[], &["p/a"]), Some(not_in_full::MEMBERS));
    }

    /// The forms of an entry, and what each of them leaves open.
    #[test]
    fn the_forms_of_an_entry() {
        const MORE: Option<&str> = Some(not_in_full::MEMBERS);
        assert_eq!(note(&["a/package.json"], &[], &["a"]), None);
        // What is taken out cannot hide a member.
        assert_eq!(note(&["!p/{1..3}"], &[], &[]), None);
        assert_eq!(note(&["!p/[ab]"], &["p/a"], &[]), None);
        // One that is too long to be compared.
        let long = "x".repeat(1025);
        assert_eq!(note(&[&format!("{long}*")], &["l"], &[]), MORE);
        assert_eq!(note(&[&format!("{}*", "x/".repeat(64))], &["l"], &[]), MORE);
        assert_eq!(note(&["x*"], &["l"], &[]), None);
    }

    /// In Cargo a name takes in a member below a folder that is left out.
    #[test]
    fn a_name_is_stronger_than_an_exclusion() {
        let run = |entries: &[&str]| {
            let w = Workspace {
                dir: "",
                members: Members::new(entries.iter().copied(), false),
                exclude: HashSet::from(["x".to_string()]),
            };
            let have = HashSet::from(["x/a"]);
            notes(&[w], &["x/a".to_string()], &have, false).remove(0)
        };
        assert_eq!(run(&["x/*"]), None);
        assert_eq!(run(&["x/a"]), Some(not_in_full::LINK));
    }
}
