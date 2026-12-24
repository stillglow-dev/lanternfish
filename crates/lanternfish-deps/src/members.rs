//! The members of a workspace (npm, pnpm, Cargo, uv) that this reader does
//! not see.
//!
//! [`notes`] answers two questions for each workspace:
//!
//! 1. **Can there be a member that I do not see?** ([`Found::hidden`]) A
//!    symbolic link is not followed, and the tools do follow it. So what a
//!    link can stand for is not known: the folder of a member, a folder above
//!    one, or nothing of the kind. The answer is `yes` unless it is certain
//!    that the workspace names neither the link nor anything below it.
//! 2. **What is to be said at the manifest of the workspace?**
//!    ([`Found::note`]) Whenever the first answer is `yes`, and also when a
//!    member is named that is not in the tree, or in a way that is not read.
//!
//! It does not answer which packages that are in the tree are members
//! ([`crate::globs::Selection`] does), nor whether a manifest that is there
//! and was not read is one: the parsers ask that of the same search that they
//! use for the others.
//!
//! What is certain, and so gives `no`:
//! - a part of a pattern that is plain text, or has `*` and `?` and nothing
//!   else that is special, does not match the name of a folder on the way;
//! - an entry with `!` takes the link out with all that can be named below
//!   it, and no later entry can take that back;
//! - `exclude` of Cargo has it.
//!
//! A submodule is in the same place ([`notes_with_submodules`]): the tree has
//! its commit and nothing of what is in it, and the tools find the packages
//! that are checked out there.
//!
//! From the first part of a pattern that is written in another way (`[ab]`,
//! `@(a|b)`, a backslash) it can name anything. A link whose name is not
//! UTF-8 has U+FFFD in it ([`crate::parser::symlinks`]), and every wildcard
//! can mean that name.
//!
//! A link counts for the workspaces that can name it and for no other one.
//!
//! The names, the patterns and the links are repository content. Names are
//! looked up; a pattern has to be compared with a link, so only the first
//! [`MAX_PATTERNS`] of a workspace are, a link is only compared with the
//! [`MAX_ABOVE`] nearest workspaces above it, and all of it takes at most
//! [`MAX_STEPS`] steps, as the search for members among the packages does.
//! Past each of these limits the answer is `yes`.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::folders::is_in;
use crate::globs::{Glob, MAX_STEPS, UsedUp, Work, part_matches, parts, way};
use crate::model::not_in_full;
use crate::parser::{dirname, ups};
use crate::work::step;

/// Most patterns of one workspace that are compared with the links below it.
pub(crate) const MAX_PATTERNS: usize = 64;
/// Most workspaces above one link that the link is compared with. One further
/// up is noted.
const MAX_ABOVE: usize = 32;
/// Most names that one `{a,b}` pattern stands for.
const MAX_ALTERNATIVES: usize = 64;
/// The longest entry that is compared, and the most folders in one.
const MAX_ENTRY: (usize, usize) = (1024, 64);

/// How a tool reads the entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Syntax {
    /// npm, yarn and pnpm: `{a,b}` stands for two entries, `!` takes out, and
    /// a wildcard matches no name that starts with a dot.
    Npm,
    /// Cargo: `!` is a letter.
    Cargo,
    /// uv: what is left out is given with `!` in front.
    Uv,
}

/// An entry with a wildcard, or one that takes out.
#[derive(Debug)]
struct Pattern {
    /// The entry it is from.
    place: usize,
    /// Up to the first part that is not read.
    parts: Vec<String>,
    /// There is such a part: from there on it can name anything.
    open: bool,
}

/// How a workspace selects its members.
#[derive(Debug, Default)]
pub(crate) struct Members {
    /// Names without a wildcard, and the place of the last entry with each.
    names: BTreeMap<String, usize>,
    /// Folders that an entry leaves again with `..`. The way back over a link
    /// leads to where the link does.
    left: Vec<Pattern>,
    patterns: Vec<Pattern>,
    /// What is taken out, as far as it is read.
    without: Vec<Pattern>,
    /// The parts of each entry that takes in, as it is written.
    written: Vec<(usize, Vec<String>)>,
    /// An entry was left out of all these, so any link can be a member.
    more: bool,
    /// An entry names members in a way that is not read.
    unread: bool,
    /// Whether a wildcard matches a dot at the start of a name.
    dots: bool,
}

impl Members {
    /// From the entries as they are written.
    pub(crate) fn new<'e>(entries: impl IntoIterator<Item = &'e str>, syntax: Syntax) -> Self {
        let mut out = Members {
            dots: syntax != Syntax::Npm,
            ..Members::default()
        };
        for (i, written) in entries.into_iter().enumerate() {
            let e = written.trim();
            // An even number of `!` takes in.
            let bare = match syntax {
                Syntax::Cargo => e,
                Syntax::Npm => e.trim_start_matches('!'),
                Syntax::Uv => e.strip_prefix('!').unwrap_or(e),
            };
            let no = (e.len() - bare.len()) % 2 == 1;
            if e.len() != written.len() && !no {
                // A folder can have a name with a space.
                let all = way(entry(written));
                let read = all.iter().copied().take_while(|p| !is_odd(p, syntax));
                let read: Vec<String> = read.map(str::to_string).collect();
                let open = read.len() < all.len();
                out.pattern(i, read, open);
            }
            if !no {
                let parts = way(entry(bare)).into_iter().map(str::to_string);
                match bare.len() <= MAX_ENTRY.0 {
                    true => out.written.push((i, parts.collect())),
                    false => out.more = true,
                }
            }
            if syntax != Syntax::Npm || !bare.contains('{') {
                out.add(i, no, bare, syntax);
                continue;
            }
            match alternatives(bare) {
                Some(all) => all.iter().for_each(|e| out.add(i, no, e, syntax)),
                None if no => {}
                None => {
                    out.unread = true;
                    out.add(i, no, bare, syntax);
                }
            }
        }
        out
    }

    /// The entries are not all that the manifest says, or not all of them
    /// were read: anything below the workspace can be a member.
    pub(crate) fn not_all(mut self) -> Self {
        // First, so that the cap does not leave it out.
        let (place, parts, open) = (usize::MAX, Vec::new(), true);
        self.patterns.insert(0, Pattern { place, parts, open });
        self
    }

    fn pattern(&mut self, place: usize, parts: Vec<String>, open: bool) {
        if self.patterns.len() < MAX_PATTERNS {
            self.patterns.push(Pattern { place, parts, open });
        } else {
            self.more = true;
        }
    }

    fn add(&mut self, place: usize, no: bool, text: &str, syntax: Syntax) {
        step(1);
        let e = entry(text);
        if e.is_empty() || e == "." {
            return;
        }
        if e.len() > MAX_ENTRY.0 || e.split('/').count() > MAX_ENTRY.1 {
            self.more |= !no;
            return;
        }
        let all = way(e);
        let read: Vec<&str> = all
            .iter()
            .copied()
            .take_while(|p| !is_odd(p, syntax))
            .collect();
        let open = read.len() < all.len();
        let owned = |parts: &[&str]| parts.iter().map(|p| (*p).to_string()).collect();
        if no {
            // One that is not read takes out nothing for certain.
            if !open && self.without.len() < MAX_PATTERNS {
                let parts = owned(&read);
                self.without.push(Pattern { place, parts, open });
            }
            return;
        }
        if e.split('/').any(|p| p == "..") {
            let mut so_far: Vec<&str> = Vec::new();
            for p in e.split('/').filter(|p| !matches!(*p, "" | ".")) {
                if p == ".." && so_far.last().is_some_and(|l| *l != "..") {
                    if self.left.len() < MAX_PATTERNS {
                        let open = so_far.iter().any(|p| is_odd(p, syntax));
                        let read: Vec<&str> = so_far
                            .iter()
                            .copied()
                            .take_while(|p| !is_odd(p, syntax))
                            .collect();
                        let parts = owned(&read);
                        self.left.push(Pattern { place, parts, open });
                    } else {
                        self.more = true;
                    }
                    so_far.pop();
                } else {
                    so_far.push(p);
                }
            }
        }
        if !e.contains(['*', '?', '[']) {
            // For npm it is no name then, and what it is is not read.
            if open && syntax == Syntax::Npm {
                self.unread = true;
            } else {
                let name = crate::jvm::normalize_path(e).unwrap_or_else(|| e.to_string());
                self.names.insert(name, place);
            }
            if !open {
                return;
            }
        }
        self.pattern(place, owned(&read), open);
    }

    /// The entries that take something out whatever comes after them. npm
    /// forgets one if the text of a later entry is a name that it matches.
    fn lasting(&self, work: &mut Work) -> Result<Vec<&Pattern>, UsedUp> {
        let mut gone: HashSet<usize> = HashSet::new();
        for w in &self.without {
            let glob = w.glob();
            for (_, parts) in self.written.iter().filter(|(at, _)| *at > w.place) {
                work.spend(1 + parts.len())?;
                let parts: Vec<&str> = parts.iter().map(String::as_str).collect();
                if gone.contains(&w.place) || glob.names(&parts, work)? {
                    gone.insert(w.place);
                    break;
                }
            }
        }
        let all = self.without.iter();
        Ok(all.filter(|w| !gone.contains(&w.place)).collect())
    }
}

/// Whether a part of an entry has more than plain text, `*` and `?`. For Cargo
/// `.*` is also the folder itself and the one above it.
fn is_odd(part: &str, syntax: Syntax) -> bool {
    part.contains(['[', ']', '(', ')', '{', '}', '\\'])
        || (syntax != Syntax::Npm && part.starts_with('.') && part.contains(['*', '?']))
}

/// An entry without what says nothing at its start and its end.
fn entry(text: &str) -> &str {
    let mut e = text;
    while let Some(r) = e.strip_prefix("./") {
        e = r;
    }
    let e = e.strip_suffix("/package.json").unwrap_or(e);
    e.trim_end_matches('/')
}

/// What of a folder that is a link a pattern can name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Names {
    /// The folder itself and nothing below it.
    Itself,
    /// Something below it, and perhaps the folder.
    Below,
}

impl Pattern {
    fn glob(&self) -> Glob<'_> {
        Glob::of(self.parts.iter().map(String::as_str).collect())
    }

    /// What it can name of the link at `path`; `None` if surely nothing.
    fn names(&self, path: &[&str], dots: bool, work: &mut Work) -> Result<Option<Names>, UsedUp> {
        work.spend(1)?;
        let mut own = self.parts.iter();
        for (i, name) in path.iter().enumerate() {
            let Some(part) = own.next() else {
                // It is shorter than the way to the link.
                return Ok(self.open.then_some(Names::Below));
            };
            let hidden = |name: &str| !dots && name.starts_with('.');
            if part == "**" {
                let named = self.open || own.any(|p| p.starts_with('.'));
                let sure = path[i..].iter().any(|n| hidden(n)) && !named;
                return Ok((!sure).then_some(Names::Below));
            }
            let sure = hidden(name) && part.starts_with(['*', '?']);
            let any = name.contains('\u{FFFD}') && part.contains(['*', '?']);
            if sure || !(any || part_matches(part, name, work)?) {
                return Ok(None);
            }
        }
        let more = self.open || own.next().is_some();
        Ok(Some(if more { Names::Below } else { Names::Itself }))
    }

    /// Whether it surely takes out all that `names` says of `path`.
    fn covers(&self, path: &[&str], names: Names, work: &mut Work) -> Result<bool, UsedUp> {
        work.spend(path.len() + self.parts.len())?;
        if path.iter().any(|n| n.contains('\u{FFFD}')) {
            return Ok(false);
        }
        if names == Names::Itself && self.glob().names(path, work)? {
            // `x/**` has what lies below `x`. Whether it has `x` too goes by
            // the tool.
            if self.parts.last().is_some_and(|p| p != "**") {
                return Ok(true);
            }
        }
        let Some(("**", above)) = self.parts.split_last().map(|(l, a)| (l.as_str(), a)) else {
            return Ok(false);
        };
        let above = Glob::of(above.iter().map(String::as_str).collect());
        for end in 1..path.len() {
            if above.names(&path[..end], work)? {
                return Ok(true);
            }
        }
        Ok(above.is_empty())
    }
}

/// What `{a,b}` in `e` stands for. `None` when it is too much, or written in
/// another way (`{1..3}`).
pub(crate) fn alternatives(e: &str) -> Option<Vec<String>> {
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
    /// Only those that are left out on every system.
    pub(crate) exclude: HashSet<String>,
}

impl Workspace<'_> {
    fn excludes(&self, rel: &str) -> bool {
        !self.exclude.is_empty()
            && !ups(rel).any(|d| self.members.names.contains_key(d))
            && ups(rel).any(|d| self.exclude.contains(d))
    }
}

/// What is known of a workspace ([`notes`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Found {
    /// What its manifest does not say, if anything.
    pub(crate) note: Option<&'static str>,
    /// Whether it can have a member that is a link, or lies behind one. What
    /// that declares is not known then. There is a note as well.
    pub(crate) hidden: bool,
}

/// What was found of a workspace so far.
#[derive(Debug, Default, Clone, Copy)]
struct Signs {
    /// A link that a name or a pattern names.
    link: bool,
    /// A name of which nothing is in the tree.
    gone: bool,
    /// A name that was not looked up.
    unsure: bool,
    /// A link that was not compared, or only with the part of a pattern that
    /// is read.
    far: bool,
}

impl Signs {
    /// The pattern can name a link.
    fn say(&mut self, pattern: &Pattern) {
        match pattern.open {
            true => self.far = true,
            false => self.link = true,
        }
    }
}

/// A workspace, and what of it was worked out for all links.
struct Side<'w, 'a> {
    of: &'w Workspace<'a>,
    lasting: Vec<&'w Pattern>,
    signs: Signs,
}

/// For each of `workspaces`, whether it can have a member that is not seen,
/// and the note on it. `have`: the folders that have a manifest.
pub(crate) fn notes(
    workspaces: &[Workspace<'_>],
    links: &[String],
    have: &HashSet<&str>,
) -> Vec<Found> {
    let mut work = Work::new(MAX_STEPS);
    let linked: HashSet<&str> = links.iter().map(String::as_str).collect();
    let mut sides: Vec<Side<'_, '_>> = workspaces
        .iter()
        .map(|of| {
            let mut side = Side {
                of,
                lasting: Vec::new(),
                signs: Signs::default(),
            };
            if side.look_up(&linked, have, &mut work).is_err() {
                side.signs.unsure = true;
                side.signs.far = !links.is_empty();
            }
            side
        })
        .collect();
    compare(&mut sides, links, &mut work);
    for side in &mut sides {
        if side.outside(links, &mut work).is_err() {
            side.signs.far = true;
        }
    }
    sides.iter().map(Side::found).collect()
}

/// [`notes`], also for the submodules at these paths. One that can be a
/// member, or have one in it, hides it as a link does; the note then says
/// that a member is not in this snapshot.
pub(crate) fn notes_with_submodules(
    workspaces: &[Workspace<'_>],
    links: &[String],
    submodules: &[String],
    have: &HashSet<&str>,
) -> Vec<Found> {
    let mut found = notes(workspaces, links, have);
    if submodules.is_empty() {
        return found;
    }
    for (f, s) in found.iter_mut().zip(notes(workspaces, submodules, have)) {
        let note = match s.note {
            Some(not_in_full::LINK) => Some(not_in_full::MEMBER),
            other => other,
        };
        f.hidden |= s.hidden;
        // The reason that says most, as in [`Side::found`].
        if f.note.is_none() || (f.note == Some(not_in_full::MEMBERS) && note.is_some()) {
            f.note = note;
        }
    }
    found
}

impl Side<'_, '_> {
    /// Look for the names, and for links on the way to them.
    fn look_up(
        &mut self,
        linked: &HashSet<&str>,
        have: &HashSet<&str>,
        work: &mut Work,
    ) -> Result<(), UsedUp> {
        let (dir, members) = (self.of.dir, &self.of.members);
        self.lasting = members.lasting(work)?;
        for (name, place) in &members.names {
            step(1);
            if !linked.is_empty() {
                work.spend(1 + name.len() / 16)?;
            }
            let at = crate::jvm::join(dir, name);
            if at.as_deref().is_some_and(|d| have.contains(d)) {
                continue;
            }
            let path = parts(name);
            if self.is_out(*place, &path, Names::Itself, work)? {
                continue;
            }
            self.signs.gone = true;
            // One link is as good as many. The folders above the workspace
            // are no links: it is in them.
            if self.signs.link || linked.is_empty() {
                continue;
            }
            let Some(at) = at else { continue };
            for d in ups(&at).take_while(|d| !is_in(d, dir)) {
                work.spend(1 + d.len() / 16)?;
                self.signs.link |= linked.contains(d);
            }
        }
        Ok(())
    }

    /// Whether an entry after the one at `place` surely takes this out.
    fn is_out(
        &self,
        place: usize,
        path: &[&str],
        names: Names,
        work: &mut Work,
    ) -> Result<bool, UsedUp> {
        for w in self.lasting.iter().filter(|w| w.place > place) {
            if w.covers(path, names, work)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether the link at `rel`, seen from the workspace, or something below
    /// it can be a member.
    fn compare(&mut self, rel: &str, work: &mut Work) -> Result<(), UsedUp> {
        let members = &self.of.members;
        let path = parts(rel);
        work.spend(1 + rel.len() / 16)?;
        self.signs.far |= members.more;
        for p in members.left.iter().chain(&members.patterns) {
            // Another one like it says nothing more.
            if p.open && self.signs.far {
                continue;
            }
            if let Some(names) = p.names(&path, members.dots, work)?
                && !self.is_out(p.place, &path, names, work)?
            {
                self.signs.say(p);
                if self.signs.link {
                    break;
                }
            }
        }
        Ok(())
    }

    /// The patterns that lead out of the workspace (`../x/*`), which can name
    /// a link that is not below it.
    fn outside(&mut self, links: &[String], work: &mut Work) -> Result<(), UsedUp> {
        if links.is_empty() {
            return Ok(());
        }
        let members = &self.of.members;
        let leads_out = |p: &&Pattern| p.parts.first().is_some_and(|p| p == "..");
        for p in members.patterns.iter().filter(leads_out) {
            work.spend(1 + self.of.dir.len() / 16)?;
            let mut at = parts(self.of.dir);
            let up = p.parts.iter().take_while(|p| *p == "..").count();
            // Out of the repository.
            let Some(stay) = at.len().checked_sub(up) else {
                continue;
            };
            at.truncate(stay);
            let own = at.into_iter().map(str::to_string);
            let from_top = Pattern {
                place: p.place,
                parts: own.chain(p.parts[up..].iter().cloned()).collect(),
                open: p.open,
            };
            for l in links {
                if self.signs.link {
                    return Ok(());
                }
                work.spend(1 + l.len() / 16)?;
                if from_top.names(&parts(l), members.dots, work)?.is_some() {
                    self.signs.say(&from_top);
                }
            }
        }
        Ok(())
    }

    fn found(&self) -> Found {
        let Signs {
            link,
            gone,
            unsure,
            far,
        } = self.signs;
        // The reason that says most.
        let note = if link {
            Some(not_in_full::LINK)
        } else if gone {
            Some(not_in_full::MEMBER)
        } else {
            (far || unsure || self.of.members.unread).then_some(not_in_full::MEMBERS)
        };
        Found {
            note,
            hidden: link || far,
        }
    }
}

/// Compare each link with the workspaces above it.
fn compare(sides: &mut [Side<'_, '_>], links: &[String], work: &mut Work) {
    let mut at: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, side) in sides.iter().enumerate() {
        at.entry(side.of.dir).or_default().push(i);
    }
    if at.is_empty() {
        return;
    }
    // A folder is looked at once, however many links are in it or below.
    let mut above = Above::default();
    // The folders of the workspaces that are over the cap for some link.
    let mut far: HashSet<&str> = HashSet::new();
    for l in links {
        let mut next = above.find(dirname(l), &at);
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
                let Some(side) = sides.get_mut(i).filter(|s| !s.signs.link) else {
                    continue;
                };
                let rel = l.strip_prefix(d).unwrap_or(l).trim_start_matches('/');
                if side.of.excludes(rel) {
                    continue;
                }
                if side.compare(rel, work).is_err() {
                    side.signs.far = true;
                }
            }
            if d.is_empty() {
                break;
            }
            next = above.find(dirname(d), &at);
        }
    }
    // Each of those, and all above it, may have the link as a member.
    let mut told: HashSet<&str> = HashSet::new();
    for d in far {
        let mut next = Some(d);
        while let Some(d) = next.filter(|d| told.insert(d)) {
            for &i in at.get(d).into_iter().flatten() {
                step(1);
                if let Some(side) = sides.get_mut(i) {
                    side.signs.far = true;
                }
            }
            if d.is_empty() {
                break;
            }
            next = above.find(dirname(d), &at);
        }
    }
}

/// Finds the nearest folder, at or above another, that has a workspace, and
/// keeps what it found for every folder on the way.
#[derive(Default)]
struct Above<'d> {
    found: HashMap<&'d str, Option<&'d str>>,
}

impl<'d> Above<'d> {
    fn find(&mut self, dir: &'d str, at: &HashMap<&str, Vec<usize>>) -> Option<&'d str> {
        let mut way = Vec::new();
        let mut hit = None;
        for d in ups(dir) {
            if let Some(f) = self.found.get(d) {
                hit = *f;
                break;
            }
            way.push(d);
            if at.contains_key(d) {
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
            members: Members::new(entries.iter().copied(), Syntax::Npm),
            exclude: HashSet::new(),
        };
        let links: Vec<String> = links.iter().map(|l| (*l).to_string()).collect();
        let found = notes(&[w], &links, &have.iter().copied().collect()).remove(0);
        assert!(!found.hidden || found.note.is_some());
        found.note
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
            members: Members::new(["*/*"], Syntax::Npm),
            exclude: HashSet::from(["x".to_string()]),
        };
        let run = |link: &str| -> Vec<bool> {
            let have = HashSet::from(["", "n"]);
            let found = notes(&[w(""), w("n")], &[link.to_string()], &have);
            assert!(found.iter().all(|f| f.hidden == f.note.is_some()));
            found.iter().map(|f| f.hidden).collect()
        };
        assert_eq!(run("n/a/b"), [false, true]);
        assert_eq!(run("n/a"), [true, true]);
        assert_eq!(run("m/a"), [true, false]);
        assert_eq!(run("x/a"), [false, false]);
        assert_eq!(run("node/x"), [true, false]);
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
                        members: Members::new(["p/*"], Syntax::Npm),
                        exclude: HashSet::new(),
                    })
                    .collect();
                all.push(Workspace {
                    dir: "",
                    members: Members::new(entries.iter().map(String::as_str), Syntax::Npm),
                    exclude: HashSet::new(),
                });
                assert_eq!(notes(&all, &links, &have).len(), n + 1);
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
                        members: Members::new(["x/*"], Syntax::Npm),
                        exclude: HashSet::new(),
                    })
                    .collect();
                out = notes(&all, &links, &HashSet::new());
            });
            (out, steps)
        };
        assert!(run(MAX_ABOVE, 3).0.iter().all(|f| *f == Found::default()));
        let (out, _) = run(MAX_ABOVE + 5, 3);
        let far = out.iter().filter(|f| f.hidden);
        assert_eq!(far.count(), 5);
        let members = Some(not_in_full::MEMBERS);
        assert!(out[..5].iter().all(|f| f.note == members));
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

    fn found_in(dir: &str, entries: &[&str], syntax: Syntax, links: &[&str]) -> Found {
        let w = Workspace {
            dir,
            members: Members::new(entries.iter().copied(), syntax),
            exclude: HashSet::new(),
        };
        let links: Vec<String> = links.iter().map(|l| (*l).to_string()).collect();
        notes(&[w], &links, &HashSet::from(["a/b", "a/b/x"])).remove(0)
    }

    /// An entry can lead out of the folder of its workspace, but not out of
    /// the repository.
    #[test]
    fn an_entry_can_lead_out_of_the_workspace() {
        let hidden = |entry: &str, link: &str| {
            let found = found_in("a/b", &[entry], Syntax::Cargo, &[link]);
            (found.hidden, found.note)
        };
        let link = (true, Some(not_in_full::LINK));
        for (entry, to) in [
            ("../q/*", "a/q/x"),
            ("../q/*", "a/q"),
            ("../../*", "c"),
            ("../q/x", "a/q"),
            ("../q/x", "a/q/x"),
        ] {
            assert_eq!(hidden(entry, to), link, "{entry} {to}");
        }
        for (entry, to) in [("../q/*", "q/x"), ("../../../*", "c"), ("../*", "c/d")] {
            assert_eq!(hidden(entry, to), (false, None), "{entry} {to}");
        }
    }

    /// Where the tools differ in how they read an entry.
    #[test]
    fn each_tool_reads_the_entries_its_way() {
        let hidden =
            |entries: &[&str], syntax, link: &str| found_in("", entries, syntax, &[link]).hidden;
        use Syntax::{Cargo, Npm, Uv};
        // A name with a dot in front.
        for (syntax, want) in [(Npm, false), (Cargo, true), (Uv, true)] {
            assert_eq!(hidden(&["q/*"], syntax, "q/.x"), want);
            assert_eq!(hidden(&["**"], syntax, "q/.x"), want);
        }
        assert!(hidden(&["**/.x"], Npm, "q/.x"));
        // `!` takes out, or is a letter.
        for (syntax, want) in [(Npm, false), (Cargo, true), (Uv, false)] {
            assert_eq!(hidden(&["q/*", "!q/x"], syntax, "q/x"), want);
        }
        assert!(hidden(&["q/x*", "!q/*", "q/xy"], Npm, "q/xz"));
        assert!(!hidden(&["q/x*", "!q/*", "r/*"], Npm, "q/xz"));
        // yarn lets an entry take in again what one before it took out.
        assert!(hidden(&["!q/x", "q/*"], Npm, "q/x"));
        // How many letters stand for what is not text is not known.
        assert!(hidden(&["q/?"], Npm, "q/\u{FFFD}\u{FFFD}"));
        assert!(!hidden(&["q/xy"], Npm, "q/\u{FFFD}\u{FFFD}"));
        // `.*` is also the folder above, for Cargo.
        assert!(hidden(&["q/.*"], Cargo, "q/x"));
        assert!(!hidden(&["q/.*"], Npm, "q/x"));
        // A folder whose name starts with a space.
        assert!(hidden(&[" q/*"], Npm, " q/x") && hidden(&[" q/*"], Npm, "q/x"));
        // A later entry that is not compared may bring back what was out.
        let long = "x".repeat(MAX_ENTRY.0 + 1);
        assert!(hidden(&["q/*", "!q/x", &long], Npm, "q/x"));
        let long = format!("q/{{{0},{0}}}", "y".repeat(MAX_ENTRY.0 - 100));
        assert!(hidden(&["q/x", "q/x*", "!q/x*", &long], Npm, "q/xz"));
    }

    /// With no steps left nothing is certain, and there is a note.
    #[test]
    fn without_steps_every_workspace_with_a_link_is_in_doubt() {
        let run = |entries: &[&str], links: &[&str]| found_in("", entries, Syntax::Npm, links);
        for entries in [&["q/*"][..], &["q/x"], &["../q/*"], &["q/*", "!q/x"]] {
            assert!(!run(entries, &["r/x"]).hidden, "{entries:?}");
            crate::globs::MOST.set(0);
            let found = run(entries, &["r/x"]);
            assert!(found.hidden && found.note.is_some(), "{entries:?}");
            assert!(!run(entries, &[]).hidden, "{entries:?}");
            crate::globs::MOST.set(usize::MAX);
        }
        // Also a link that is not below the workspace.
        for entry in ["../q/*", "../q/x"] {
            let run = || found_in("a/b", &[entry], Syntax::Npm, &["a/r/x"]);
            assert!(!run().hidden, "{entry}");
            crate::globs::MOST.set(0);
            assert!(run().hidden, "{entry}");
            crate::globs::MOST.set(usize::MAX);
        }
    }

    /// In Cargo a name takes in a member below a folder that is left out.
    #[test]
    fn a_name_is_stronger_than_an_exclusion() {
        let run = |entries: &[&str]| {
            let w = Workspace {
                dir: "",
                members: Members::new(entries.iter().copied(), Syntax::Cargo),
                exclude: HashSet::from(["x".to_string()]),
            };
            notes(&[w], &["x/a".to_string()], &HashSet::new())
                .remove(0)
                .note
        };
        assert_eq!(run(&["x/*"]), None);
        assert_eq!(run(&["x/a"]), Some(not_in_full::LINK));
    }
}
