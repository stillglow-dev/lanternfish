//! The publications that scripts declare: `publications { x(MavenPublication) {
//! ... } }`, for the project of the script or for others, with the names that
//! they give themselves.
//!
//! A publication is declared where `MavenPublication` stands in the call that
//! makes it. In its block an `artifactId`, a `groupId` and a `version` are read
//! when they stand there by themselves; without one the project has its own. One
//! that is set in any other place (`publications.withType(MavenPublication) {
//! ... }`, a branch) can be another one, and so can the name of each publication
//! that this is for.

use std::collections::HashSet;

use super::cond::Asked;
use super::places::is_control;
use super::{
    Block, Facts, Gradle, Kind, Names, Placed, Project, Scanner, Site, Spread, Targets, Val,
    logical_end, val_of,
};
use crate::work::step;

/// Most publications that are read of one script.
const MAX_PUBS: usize = 64;

/// Most projects without a script that are looked at for them, in one build.
pub(super) const MAX_BARE: usize = 2_000;

/// Most calls in a row behind a function that gives publications.
const MAX_CHAIN: usize = 8;

/// Whether what is in the block is of the same thing as what is around it.
fn is_passed(b: &Block) -> bool {
    const SAME: &[&str] = &["afterEvaluate", "also", "each", "forEach", "let", "run"];
    is_control(&b.name) || SAME.contains(&b.name.as_str())
}

/// Whether what is in `blocks` runs when the project is read.
fn is_late(blocks: &[Block]) -> bool {
    let late = ["afterEvaluate", "projectsEvaluated"];
    blocks.iter().any(|b| late.contains(&b.name.as_str()))
}

/// One publication, or what changes others.
#[derive(Debug, Clone)]
pub(super) struct Declared {
    /// Its first token.
    pub(super) at: usize,
    pub(super) line: u32,
    /// Its name in the container, when that is a plain string.
    pub(super) name: Option<String>,
    /// The projects that it is for; none: that of the script.
    pub(super) to: Vec<Spread>,
    /// For projects that are not known.
    pub(super) for_unknown: bool,
    pub(super) names: Names,
    /// What it is behind, by the place in [`Facts::conds`].
    pub(super) conds: Vec<usize>,
    pub(super) group: Named,
    pub(super) artifact: Named,
    pub(super) version: Named,
    /// It makes none, and gives a name to those that are there: to the one with
    /// its name, or to all.
    pub(super) changes: bool,
    /// It runs when the project is read (`afterEvaluate`).
    late: bool,
    /// It is made when something asks for it: `register`.
    lazy: bool,
    /// It is a name of the archives, and no publication.
    archives: bool,
    /// The id of the plugin that the project registers there.
    marker: Option<super::gradle_reach::Named>,
}

impl Declared {
    fn says_nothing(&self) -> bool {
        let set = [&self.group, &self.artifact, &self.version];
        set.iter().all(|n| matches!(n, Named::Its))
    }
}

/// A part of the name of a publication.
#[derive(Debug, Clone, Default)]
pub(super) enum Named {
    /// That of the project.
    #[default]
    Its,
    Given(Val, u32),
    /// Given in a way that is not read.
    Open,
}

/// A publication of one project.
#[derive(Debug, Clone)]
pub(super) struct Found {
    name: Option<String>,
    /// `None`: that of the project, unless `lost`.
    pub(super) group: Option<String>,
    /// It gives itself a group that is not known.
    pub(super) lost: bool,
    /// Its group is one of two: a guess.
    pub(super) doubt: bool,
    /// `None`: it is not known.
    pub(super) artifact: Option<String>,
    /// `None`: that of the project, unless `open`.
    pub(super) version: Option<String>,
    /// It gives itself a version that is not known.
    pub(super) open: bool,
    /// The name is that of the project, which can have another one.
    pub(super) guess: bool,
    /// It says its `artifactId` itself.
    says: bool,
    /// The project has it for certain.
    pub(super) sure: bool,
    /// The script, and the line of the name, or of the publication.
    pub(super) script: usize,
    pub(super) line: u32,
}

/// What [`Gradle::declared`] finds: the project of the script, the script, the
/// thing, and whether it is for certain.
type Said<'g> = (&'g Project, usize, &'g Declared, bool);

impl Found {
    /// Whether the project has it for certain, by this name.
    pub(super) fn is_settled(&self) -> bool {
        self.sure && !(self.guess || self.doubt || self.lost)
    }

    /// Take what a later block says of the same publication; `own`: the name of
    /// the project, when it is known; `sure`: whether that block runs when there
    /// is one.
    fn change(&mut self, new: &Found, own: Option<&str>, makes: bool, sure: bool) {
        // Of one that need not be there nothing counts for certain when the later
        // block can make it.
        let fresh = makes && !self.sure;
        if new.says {
            // A block that need not run leaves the name open: it is a guess.
            let same = self.artifact == new.artifact;
            self.guess = new.guess || !(sure || same);
            // For a guess the one that is known is better than none.
            if sure || new.artifact.is_some() {
                self.artifact.clone_from(&new.artifact);
            }
            (self.script, self.line) = (new.script, new.line);
        } else if fresh && self.artifact.as_deref() != own {
            self.guess = true;
        }
        if new.lost || new.group.is_some() {
            let same = !new.lost && !self.lost && new.group == self.group;
            self.lost = new.lost;
            self.doubt = !sure && (!same || self.doubt);
            self.group.clone_from(&new.group);
        } else if fresh {
            self.doubt |= self.group.is_some();
        }
        if new.open || new.version.is_some() {
            let same = !new.open && !self.open && new.version == self.version;
            self.open = new.open || !(sure || same);
            self.version.clone_from(&new.version);
        } else if fresh {
            self.open |= self.version.is_some();
        }
        self.says |= new.says;
    }
}

/// What a script says of the publications that a project has.
#[derive(Debug, Default)]
pub(super) struct Has {
    pub(super) all: Vec<Found>,
    /// There are some whose condition does not hold for the project.
    pub(super) held: bool,
    /// There can be more of them.
    pub(super) over: bool,
}

/// The functions that give publications which are there.
const FINDS: &[&str] = &[
    "all",
    "configureEach",
    "each",
    "existing",
    "findByName",
    "forEach",
    "getAt",
    "getByName",
    "getting",
    "matching",
    "named",
    "withType",
];

/// Those of them that name one.
const BY_NAME: &[&str] = &["existing", "findByName", "getAt", "getByName", "named"];

/// Those that leave some out.
const FILTERS: &[&str] = &["filter", "findAll", "matching"];

impl Scanner<'_> {
    /// Keep the publication that the word `MavenPublication` at `i` is a part of.
    pub(super) fn publication(&mut self, i: usize, blocks: &[Block]) {
        let p = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
        let Some(last) = i.checked_sub(1) else { return };
        // `create<MavenPublication>("x") {`, or `x(MavenPublication) {`,
        // `create("x", MavenPublication) {`, `by creating(MavenPublication::class)`.
        let (word, mut end) = if p(last, '<') && p(i + 1, '>') {
            let end = match p(i + 2, '(') {
                true => self.m.get(i + 2).copied().filter(|&c| c > i),
                false => Some(i + 1),
            };
            (last.checked_sub(1), end)
        } else {
            let open = (last.saturating_sub(super::MAX_TYPE)..=last).rev();
            let open = open.take_while(|&k| !(p(k, '{') || p(k, ')') || p(k, ';')));
            let open = open.filter(|&k| p(k, '(')).last();
            let close = open.and_then(|o| self.m.get(o).copied());
            (
                open.and_then(|o| o.checked_sub(1)),
                close.filter(|&c| c > i),
            )
        };
        let (Some(word), Some(close)) = (word, end.take()) else {
            return;
        };
        let Some(called) = self.tok(word).filter(|t| t.kind != Kind::Punct) else {
            return;
        };
        let (called, line) = (called.text.clone(), called.line);
        // In a `publications` block, or behind that word.
        let around = blocks.iter().rev().find(|b| !is_passed(b));
        let named = word > 1 && p(word - 1, '.') && self.toks[word - 2].is_id("publications");
        if !(named || around.is_some_and(|b| b.name == "publications" || b.name == "container")) {
            // One that is made in another way.
            let makes = [
                "create",
                "creating",
                "maybeCreate",
                "register",
                "registering",
            ];
            self.f.pubs_unread |= makes.contains(&called.as_str());
            return;
        }
        let changes = FINDS.contains(&called.as_str());
        const MAKES: &[&str] = &["create", "maybeCreate", "register"];
        let text = || {
            let all = self.toks.get(word..close)?;
            super::plain_str(all.iter().find(|t| t.kind == Kind::Str)?)
        };
        // `val x by creating(MavenPublication::class) {`.
        let by = || {
            let name = word
                .checked_sub(2)
                .filter(|_| self.toks[word - 1].is_id("by"))?;
            self.tok(name).map(|t| t.text.clone())
        };
        let name = match called.as_str() {
            c if MAKES.contains(&c) || BY_NAME.contains(&c) => text(),
            "creating" | "registering" | "getting" => by(),
            _ => (!changes).then(|| called.clone()),
        };
        // One of those that are there, and it is not known which.
        let some = name.is_none() && (BY_NAME.contains(&called.as_str()) || called == "getting");
        self.declare(word, close + 1, line, (name, changes, some), blocks);
    }

    /// Keep what the block at `i` says of publications that are there without the
    /// word `MavenPublication`: `publications { x { ... } }`, `all { ... }`.
    pub(super) fn changed(&mut self, i: usize, blocks: &[Block]) {
        let p = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
        let Some(word) = self.callee(i).filter(|&w| w < i) else {
            return;
        };
        let head = self.toks.get(word..i).unwrap_or(&[]);
        crate::work::step(head.len().min(super::MAX_HEAD_TOKS));
        let of_type = |t: &super::Tok| t.is_id("MavenPublication") || t.is_id("IvyPublication");
        if head.len() > super::MAX_HEAD_TOKS || head.iter().any(of_type) {
            return;
        }
        let Some(called) = self.tok(word).filter(|t| t.kind == Kind::Ident) else {
            return;
        };
        let (called, line) = (called.text.clone(), called.line);
        let passes = |b: &&Block| is_control(&b.name) || b.name == "afterEvaluate";
        let around = blocks.iter().rev().find(|b| !passes(b));
        let member = word > 1 && p(word - 1, '.');
        let named = member && self.toks[word - 2].is_id("publications");
        let inside = !member && around.is_some_and(|b| b.name == "publications");
        let other = ["afterEvaluate", "publications"].contains(&called.as_str());
        if !(named || inside) || is_control(&called) || other {
            return;
        }
        let finds = FINDS.contains(&called.as_str());
        let name = match BY_NAME.contains(&called.as_str()) {
            true => head
                .iter()
                .find(|t| t.kind == Kind::Str)
                .and_then(super::plain_str),
            false => (!finds).then(|| called.clone()),
        };
        // `x { ... }` is a function in Kotlin.
        if !finds && (self.kotlin || word + 1 != i) {
            self.f.pubs_unread |= inside;
            return;
        }
        let some = name.is_none() && BY_NAME.contains(&called.as_str());
        self.declare(word, i, line, (name, true, some), blocks);
    }

    /// Keep the publication that is made or changed by the word at `word`, whose
    /// call ends before `open`. `what`: its name, whether it changes one that is
    /// there, and whether it is not known which.
    fn declare(
        &mut self,
        word: usize,
        mut open: usize,
        line: u32,
        (name, changes, mut some): (Option<String>, bool, bool),
        blocks: &[Block],
    ) {
        let p = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
        let to = self.publishing_of(blocks);
        let to = to.unwrap_or_else(|| self.targets(blocks));
        let mut found = Declared {
            at: word,
            line,
            name,
            for_unknown: matches!(to, Targets::Unknown),
            names: self.names(blocks, &to),
            to: match to {
                Targets::These(all) => all,
                _ => Vec::new(),
            },
            conds: self.conds(open.max(word + 1) - 1),
            group: Named::Its,
            artifact: Named::Its,
            version: Named::Its,
            changes,
            late: is_late(blocks),
            lazy: self.is_lazy(word, blocks),
            archives: false,
            marker: None,
        };
        // `withType<MavenPublication>().configureEach {`, `.matching { ... }.all {`.
        for _ in 0..MAX_CHAIN {
            let Some(next) = self
                .tok(open + 1)
                .filter(|t| p(open, '.') && t.kind == Kind::Ident)
            else {
                break;
            };
            let filter = FILTERS.contains(&next.text.as_str());
            some |= filter;
            open += 2;
            for bracket in ['(', '{'] {
                let close = self.m.get(open).copied().filter(|&c| c > open);
                if p(open, bracket) && (bracket == '(' || filter) {
                    open = close.map_or(open, |c| c.saturating_add(1));
                }
            }
        }
        if p(open, '{') {
            self.names_in(open, &mut found);
        }
        let parts = [&mut found.group, &mut found.artifact, &mut found.version];
        for part in parts
            .into_iter()
            .filter(|n| some && !matches!(n, Named::Its))
        {
            *part = Named::Open;
        }
        // One that is named is there, whatever is said of it.
        if found.says_nothing() && changes && found.name.is_none() {
            return;
        }
        self.keep(found);
    }

    fn keep(&mut self, found: Declared) {
        // Perhaps it is one of the project of the script: see `whose_apply`.
        let either = found.conds.iter().any(|c| self.eithers.contains(c));
        let own = either.then(|| {
            self.f.conds.push(super::cond::Cond::Open);
            Declared {
                to: Vec::new(),
                for_unknown: false,
                names: super::Names::Script,
                conds: vec![self.f.conds.len() - 1],
                ..found.clone()
            }
        });
        for found in std::iter::once(found).chain(own) {
            match self.f.pubs.len() {
                0..MAX_PUBS => self.f.pubs.push(found),
                _ => self.f.pubs_over = true,
            }
        }
    }

    /// Keep the name that the word at `i` gives a publication outside of the block of
    /// it: `publications.x.artifactId = 'z'`, `publications { x.version = '2' }`.
    pub(super) fn dotted(&mut self, i: usize, blocks: &[Block]) {
        const WORDS: &[&str] = &[
            "artifactId",
            "groupId",
            "version",
            "setArtifactId",
            "setGroupId",
            "setVersion",
        ];
        let v = super::rule::View {
            toks: self.toks,
            m: self.m,
            kotlin: self.kotlin,
        };
        let word = v.text(i);
        if !WORDS.contains(&word) || i == 0 || !v.p(i - 1, '.') {
            return;
        }
        let value = if v.p(i + 1, '=') && !v.p(i + 2, '=') {
            let end = logical_end(self.toks, self.m, i + 2, true);
            self.toks.get(i + 2..end)
        } else if v.p(i + 1, '(') {
            v.pair(i + 1).and_then(|c| self.toks.get(i + 2..c))
        } else {
            None
        };
        let first = v.chain_start(i);
        let starts = v.begins(first) || first > 0 && v.after_head(first - 1);
        let Some(value) = value.filter(|v| !v.is_empty() && starts) else {
            return;
        };
        step(i - first);
        let holder = (first..i).find(|&k| v.id(k, "publications"));
        let inside = || {
            let around = blocks.iter().rev().find(|b| !is_passed(b));
            around.is_some_and(|b| b.name == "publications")
        };
        // Where the way to the publication starts.
        let from = match holder {
            Some(k) => k + 1,
            None if inside() => first,
            None => return,
        };
        let way = self.toks.get(from..i - 1).unwrap_or(&[]);
        let all_of = |t: &[super::Tok]| t.iter().any(|t| t.is_p('*'));
        let (name, some) = match way {
            [n] if holder.is_none() && n.kind == Kind::Ident => {
                // The parameter of a block over them is seen to by that.
                let own = blocks.last().is_some_and(|b| {
                    let named = self.parameters(b.at);
                    n.is_id("it") || named.1 == Some(n.text.as_str())
                });
                if own {
                    return;
                }
                (Some(n.text.clone()), false)
            }
            [dot, n] if dot.is_p('.') && n.kind == Kind::Ident => (Some(n.text.clone()), false),
            [o, s, c, ..] if o.is_p('[') && c.is_p(']') => {
                let name = super::plain_str(s);
                let some = name.is_none();
                (name, some)
            }
            [dot, f, o, s, ..]
                if dot.is_p('.') && o.is_p('(') && BY_NAME.contains(&f.text.as_str()) =>
            {
                let name = super::plain_str(s);
                let some = name.is_none();
                (name, some)
            }
            way => (None, !all_of(way)),
        };
        let publishing = (first..i).find(|&k| v.id(k, "publishing")).or(holder);
        let to = publishing.and_then(|k| self.receiver(k, blocks));
        let to = to.or_else(|| self.publishing_of(blocks));
        let to = to.unwrap_or_else(|| self.targets(blocks));
        let line = self.toks[i].line;
        let given = match some {
            true => Named::Open,
            false => Named::Given(super::value_of(value), line),
        };
        let mut found = Declared {
            at: i,
            line,
            name,
            for_unknown: matches!(to, Targets::Unknown),
            names: self.names(blocks, &to),
            to: match to {
                Targets::These(all) => all,
                _ => Vec::new(),
            },
            conds: self.conds(i),
            group: Named::Its,
            artifact: Named::Its,
            version: Named::Its,
            changes: true,
            late: is_late(blocks),
            lazy: false,
            archives: false,
            marker: None,
        };
        *match word.trim_start_matches("set").to_lowercase().as_str() {
            "artifactid" => &mut found.artifact,
            "groupid" => &mut found.group,
            _ => &mut found.version,
        } = given;
        self.keep(found);
    }

    /// What is said at `at` of the projects that `blocks` are for.
    fn said(&self, at: usize, blocks: &[Block]) -> Declared {
        let to = self.targets(blocks);
        Declared {
            at,
            line: self.toks.get(at).map_or(1, |t| t.line),
            name: None,
            for_unknown: matches!(to, Targets::Unknown),
            names: self.names(blocks, &to),
            to: match to {
                Targets::These(all) => all,
                _ => Vec::new(),
            },
            conds: self.conds(at),
            group: Named::Its,
            artifact: Named::Its,
            version: Named::Its,
            changes: false,
            late: is_late(blocks),
            lazy: false,
            archives: false,
            marker: None,
        }
    }

    /// Keep the plugin `id` that the block at `i` registers.
    pub(super) fn marker(&mut self, i: usize, id: super::gradle_reach::Named, blocks: &[Block]) {
        let found = Declared {
            marker: Some(id),
            ..self.said(i, blocks)
        };
        match self.f.markers.len() {
            0..MAX_PUBS => self.f.markers.push(found),
            _ => self.f.pubs_over = true,
        }
    }

    /// Keep that the word at `i` says whether the plugins of a project are published
    /// by themselves: `gradlePlugin { automatedPublishing = false }`.
    pub(super) fn automated(&mut self, i: usize, blocks: &[Block]) {
        const WORDS: &[&str] = &[
            "automatedPublishing",
            "isAutomatedPublishing",
            "setAutomatedPublishing",
        ];
        let is = |k: usize, w: &str| self.tok(k).is_some_and(|t| t.is_id(w));
        let p = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
        if !WORDS.iter().any(|w| is(i, w)) {
            return;
        }
        // Where the value is: `= false`, `.set(false)`, `(false)`.
        let at = match i + 1 {
            k if p(k, '=') || p(k, '(') => k + 1,
            k if p(k, '.') && is(k + 1, "set") => k + 3,
            k => k,
        };
        let whole = super::logical_end(self.toks, self.m, i, true) <= at + 2;
        if is(at, "true") && whole {
            return;
        }
        let mut found = self.said(i, blocks);
        // Any other value may be `true`.
        if !(is(at, "false") && whole) {
            self.f.conds.push(super::cond::Cond::Open);
            found.conds.push(self.f.conds.len() - 1);
        }
        match self.f.no_markers.len() {
            0..MAX_PUBS => self.f.no_markers.push(found),
            _ => self.f.pubs_over = true,
        }
    }

    /// The projects whose `publishing` or `publications` one of `blocks` is called
    /// on: `project(":x").publishing { ... }`.
    fn publishing_of(&self, blocks: &[Block]) -> Option<Targets> {
        blocks.iter().enumerate().rev().find_map(|(k, b)| {
            let on = b.name == "publishing" || b.name == "publications";
            let word = self.callee(b.at).filter(|_| on)?;
            self.receiver(word, blocks.get(..k)?)
        })
    }

    /// Whether the call at `word` runs its block only when something asks for what
    /// it gives.
    fn is_lazy(&self, word: usize, blocks: &[Block]) -> bool {
        const LAZY: &[&str] = &[
            "register",
            "registering",
            "named",
            "existing",
            "configureEach",
        ];
        let called = self
            .tok(word)
            .is_some_and(|t| LAZY.contains(&t.text.as_str()));
        called || blocks.iter().any(|b| LAZY.contains(&b.name.as_str()))
    }

    /// Keep the name that the statement at `i` gives the archives:
    /// `archivesName = "x"`, `base.archivesName.set("x")`.
    pub(super) fn archives(&mut self, i: usize, blocks: &[Block]) {
        let v = super::rule::View {
            toks: self.toks,
            m: self.m,
            kotlin: self.kotlin,
        };
        let value = if v.p(i + 1, '=') && !v.p(i + 2, '=') {
            let end = logical_end(self.toks, self.m, i + 2, true);
            self.toks.get(i + 2..end)
        } else if v.p(i + 1, '.') && v.id(i + 2, "set") && v.p(i + 3, '(') {
            v.pair(i + 3).and_then(|c| self.toks.get(i + 4..c))
        } else {
            return;
        };
        // `val archivesName = ...` is a variable.
        let first = v.chain_start(i);
        let to = self.targets(blocks);
        let found = Declared {
            at: i,
            line: self.toks[i].line,
            name: None,
            for_unknown: matches!(to, Targets::Unknown) || !v.begins(first),
            names: self.names(blocks, &to),
            to: match to {
                Targets::These(all) => all,
                _ => Vec::new(),
            },
            conds: self.conds(i),
            group: Named::Its,
            artifact: match value {
                Some(value) => Named::Given(val_of(value), self.toks[i].line),
                None => Named::Open,
            },
            version: Named::Its,
            changes: true,
            late: is_late(blocks),
            lazy: true,
            archives: true,
            marker: None,
        };
        match self.f.archives.len() {
            0..MAX_PUBS => self.f.archives.push(found),
            _ => self.f.pubs_over = true,
        }
    }

    /// The names that the block at `open` gives a publication.
    fn names_in(&self, open: usize, found: &mut Declared) {
        let v = super::rule::View {
            toks: self.toks,
            m: self.m,
            kotlin: self.kotlin,
        };
        let end = v.pair(open).unwrap_or(self.toks.len());
        let mine = self.parameters(open).1;
        // The end of the branch, and of a block that is about something else.
        let (mut branch, mut other) = (0usize, 0usize);

        let mut k = open + 1;
        while k < end {
            step(1);
            let Some(t) = self.toks.get(k) else { break };
            if t.is_p('{') && k >= other {
                let head = k.checked_sub(1).filter(|&c| v.p(c, ')'));
                let word = match head {
                    Some(c) => v.pair(c).and_then(|o| o.checked_sub(1)),
                    None => k.checked_sub(1),
                };
                let word = word.map_or("", |w| self.toks[w].text.as_str());
                let close = v.pair(k).unwrap_or(end);
                match is_control(word) || word == "afterEvaluate" {
                    true => branch = branch.max(close),
                    // The names in it are those of the publication.
                    false if word == "pom" => {}
                    false => other = close,
                }
            } else if t.is_id("if") {
                let whole = super::cond::statement_end(&v, k);
                branch = branch.max(whole.unwrap_or(end));
            }
            let set = match t.text.as_str() {
                "artifactId" | "setArtifactId" => &mut found.artifact,
                "groupId" | "setGroupId" => &mut found.group,
                "version" | "setVersion" => &mut found.version,
                _ => {
                    k += 1;
                    continue;
                }
            };
            let first = match k.checked_sub(2).filter(|_| v.p(k - 1, '.')) {
                Some(o) if v.id(o, "it") || v.id(o, "this") => o,
                Some(o) if mine.is_some_and(|w| v.id(o, w)) => o,
                Some(_) => {
                    k += 1;
                    continue;
                }
                None => k,
            };
            // `artifactId = "x"`, `artifactId 'x'`, `setArtifactId("x")`.
            let value = if v.p(k + 1, '=') && !v.p(k + 2, '=') {
                let end = logical_end(self.toks, self.m, k + 2, true);
                self.toks.get(k + 2..end)
            } else if v.p(k + 1, '(') {
                v.pair(k + 1).and_then(|c| self.toks.get(k + 2..c))
            } else if v.toks.get(k + 1).is_some_and(|n| n.kind == Kind::Str) {
                self.toks.get(k + 1..k + 2)
            } else {
                None
            };
            let starts = v.begins(first) || first > 0 && v.after_head(first - 1);
            // In a block in it (`pom { ... }`) it can be of something else.
            let inner = k < other;
            let Some(value) = value.filter(|_| starts && !(inner && t.is_id("version"))) else {
                k += 1;
                continue;
            };
            *set = match k < branch || inner {
                true => Named::Open,
                false => Named::Given(super::value_of(value), t.line),
            };
            k += 1;
        }
    }
}

impl Gradle<'_> {
    /// The publications that scripts declare for `p`, and those that the plugin
    /// for plugins makes.
    pub(super) fn found(&self, p: &Project) -> Has {
        let (mut all, held, over) = self.declared(p, |f| &f.pubs);
        // What waits for the end of the project comes last.
        all.sort_by_key(|(_, _, d, _)| d.late);
        // A script of it makes some in a way that is not read.
        let own = self.scripts_for(p).into_iter();
        let mut own = own.filter(|(from, ..)| super::runs::is_same(from, p));
        let unread = |s: usize| self.scripts.get(s).is_some_and(|s| s.facts.pubs_unread);
        let mut more = own.any(|(_, s, _)| unread(s));
        let own = p.named.then_some(p.name.as_str());
        let mut out: Vec<Found> = Vec::new();
        // What counts for each publication from there on.
        let mut each: Vec<Found> = Vec::new();
        let start = |mut new: Found, each: &[Found]| {
            // Its own block runs after these.
            let block = new.clone();
            (new.says, new.lost, new.doubt, new.open) = (false, false, false, false);
            (new.group, new.version) = (None, None);
            (new.artifact, new.guess) = (Some(p.name.clone()), own.is_none());
            for e in each {
                new.change(e, own, false, e.sure);
            }
            new.change(&block, own, false, true);
            new
        };
        // One is there that nothing which is read makes.
        let mut unsaid = false;
        let of_plugin = self.of_plugin(p);
        for (from, s, d, sure) in all {
            let new = self.named_of(p, from, s, d, sure);
            // One of the plugin that is changed before the others are looked at.
            let is = |f: &&Found| f.name.is_some() && f.name == new.name;
            if d.changes
                && let Some(one) = of_plugin.iter().find(is)
                && !out.iter().any(|f| f.name == new.name)
            {
                out.push(start(one.clone(), &each));
            }
            // The same one again: what the last block says counts.
            let same = |f: &&mut Found| f.name.is_some() && f.name == new.name;
            match (out.iter_mut().find(same), d.changes) {
                (Some(have), changes) => {
                    have.change(&new, own, !changes, new.sure);
                    have.sure |= new.sure;
                }
                (None, false) => out.push(start(new, &each)),
                // One that a plugin makes, or that is not read; there can be more.
                (None, true) if new.name.is_some() && d.says_nothing() => unsaid = true,
                (None, true) if new.name.is_some() => {
                    let says = new.says;
                    let mut new = start(new, &each);
                    new.guess |= !says;
                    out.push(new);
                    more = true;
                }
                (None, true) => {
                    for have in &mut out {
                        have.change(&new, own, false, new.sure);
                    }
                    each.push(new);
                }
            }
        }
        for new in of_plugin {
            if !out.iter().any(|f| f.name.is_some() && f.name == new.name) {
                out.push(start(new, &each));
            }
        }
        if more && !out.is_empty() && out.iter().all(|f| f.guess || f.artifact.as_deref() != own) {
            let mut one = self.plain(p, None);
            one.guess = true;
            out.push(one);
        }
        for f in &mut out {
            // Of a group that is not known the package can be any.
            if over || f.lost {
                f.artifact = None;
            }
        }
        Has {
            all: out,
            held,
            over: over || unsaid || more,
        }
    }

    /// The publication `name` of `p` that says nothing of itself.
    fn plain(&self, p: &Project, name: Option<String>) -> Found {
        Found {
            name,
            group: None,
            lost: false,
            doubt: false,
            artifact: Some(p.name.clone()),
            version: None,
            open: false,
            guess: !(p.named && p.placed == Placed::Known),
            says: false,
            sure: true,
            script: p.script,
            line: 1,
        }
    }

    /// The publications that `java-gradle-plugin` makes for `p` when that has it
    /// and is published: that of the project, and for each plugin one by the id
    /// of that, which Gradle finds it by.
    fn of_plugin(&self, p: &Project) -> Vec<Found> {
        let publishes = ["maven-publish", "com.gradle.plugin-publish"];
        let has = |id: &str| self.has_plugin(p, id);
        if !self.marks.contains(&p.root) {
            return Vec::new();
        }
        // `None`: it may have one of them.
        let any = |all: &[&str]| {
            let mut out = Some(false);
            for id in all {
                match has(id) {
                    Some(true) => return Some(true),
                    Some(false) => {}
                    None => out = None,
                }
            }
            out
        };
        let (publishes, makes) = (any(&publishes), any(super::cond::MARKS));
        if publishes == Some(false) || makes == Some(false) {
            return Vec::new();
        }
        let known = publishes.is_some() && makes.is_some();
        let (off, _, _) = self.declared(p, |f| &f.no_markers);
        if known && off.iter().any(|(.., sure)| *sure) {
            return Vec::new();
        }
        let (markers, _, _) = self.declared(p, |f| &f.markers);
        // A plugin that is not known need not make any.
        if !known && markers.is_empty() {
            return Vec::new();
        }
        let sure = known && off.is_empty();
        // A property names it for the plugins that read that.
        let mut main = self.plain(p, Some("pluginMaven".into()));
        main.sure = sure;
        // One without a script here has the publication of the script that says so.
        if p.script == super::given::NO_SCRIPT {
            let by = markers.first().map(|(_, s, d, _)| (*s, d.line));
            let root = || self.root_project(&p.root).map(|r| (r.script, 1));
            if let Some((s, line)) = by.or_else(root) {
                (main.script, main.line) = (s, line);
            }
        }
        if let Some(name) = self.prop(p, &["POM_ARTIFACT_ID"], true) {
            (main.artifact, main.says, main.guess) = (Some(name), true, false);
        }
        let mut out = vec![main];
        for (from, s, d, always) in markers {
            step(1);
            let Some(id) = &d.marker else { continue };
            let id = self.plugin_id(from, id).filter(|id| !id.contains('$'));
            out.push(Found {
                lost: id.is_none(),
                artifact: id.as_ref().map(|id| format!("{id}.gradle.plugin")),
                group: id,
                guess: false,
                says: true,
                sure: sure && always,
                script: s,
                line: d.line,
                ..self.plain(p, None)
            });
        }
        out
    }

    /// What `of` has in the scripts that count for `p`, in the order in which
    /// they run: the project of the script, the script, the thing, and whether
    /// it is for `p` for certain. Then whether there is one whose condition does
    /// not hold for `p`, and whether there can be more.
    fn declared<'g>(
        &'g self,
        p: &'g Project,
        of: impl Fn(&'g Facts) -> &'g [Declared],
    ) -> (Vec<Said<'g>>, bool, bool) {
        let mut out = Vec::new();
        let (mut held, mut over) = (false, false);
        let runs = self.runs_for(p);
        over |= runs.over;
        held |= runs.held;
        let mut seen: HashSet<(usize, usize, String)> = HashSet::new();
        for r in &runs.all {
            let (s, Some(from)) = (r.script, self.run_of(p, r)) else {
                continue;
            };
            let Some(f) = self.scripts.get(s).map(|s| &s.facts) else {
                continue;
            };
            over |= f.pubs_over;
            for (n, d) in of(f).iter().enumerate().filter(|(_, d)| r.has(d.at)) {
                step(1);
                // Of more than these it is not known whose they are.
                let left = self.looks.get();
                if left == 0 {
                    return (Vec::new(), false, true);
                }
                self.looks.set(left - 1);
                let own = r.is_own();
                let mut sure = r.sure && !d.for_unknown;
                if !d.to.is_empty() {
                    let hits = |sp: &&Spread| self.excluded(from, p, sp).is_none();
                    let mut hit = d.to.iter().filter(hits).peekable();
                    if hit.peek().is_none() {
                        continue;
                    }
                    sure &= hit.any(|sp| !self.may_exclude(from, p, sp));
                } else if !own && !d.for_unknown {
                    continue;
                }
                let of = Asked {
                    row: Some(p),
                    runs: from,
                };
                match self.holds(s, &d.conds, &d.to, of) {
                    Some(false) => {
                        held |= !d.changes;
                        continue;
                    }
                    Some(true) => {}
                    None => sure = false,
                }
                if seen.insert((s, n, from.path.clone())) {
                    out.push((from, s, d, sure));
                }
            }
        }
        (out, held, over)
    }

    /// The publication `d` of the script `s`, run for `from`, as one of `p`.
    fn named_of(&self, p: &Project, from: &Project, s: usize, d: &Declared, sure: bool) -> Found {
        let one = d.to.len() == 1 && d.to[0].only().is_some();
        let of = match &d.names {
            Names::Its => Some(p),
            Names::Of(Some(_)) if one => Some(p),
            Names::Of(None) if d.for_unknown => Some(p),
            Names::Script => Some(from),
            Names::Of(path) => self.named(from, path.as_deref()),
        };
        self.from.replace(Site {
            script: Some(s),
            bound: self
                .scripts
                .get(s)
                .map_or_else(Vec::new, |s| bound(&s.facts, d)),
            at: Some(d.at),
            runs: self.places.of_script.get(&from.script).copied(),
            lazy: d.lazy,
            gives: None,
        });
        // The name of the archives need not be the one that is written.
        let open = std::cell::Cell::new(false);
        // The text, when it is known.
        let read = |n: &Named| -> Option<Option<String>> {
            match n {
                Named::Its => Some(None),
                Named::Open => None,
                Named::Given(v, _) => {
                    // `name` alone is that of the publication.
                    let own = match d.archives {
                        true => of.filter(|p| p.named).map(|p| p.name.as_str()),
                        false => d.name.as_deref(),
                    };
                    let is_own = matches!(v, Val::Ref(r) if r == "name") && !d.archives;
                    if is_own {
                        return own.map(|n| Some(n.to_string()));
                    }
                    let v = &self.with_names(of, v, own)?;
                    let (text, doubt) = self.with_doubt(|| match by_name(v) {
                        Some(true) => {
                            let own = self.resolve_val(of?, v).ok();
                            own.or_else(|| {
                                let (name, sure) = self.archives_name(p)?;
                                open.set(open.get() || !sure);
                                Some(name)
                            })
                        }
                        Some(false) => of.map(|p| p.name.clone()),
                        None => self.read(of?, v),
                    });
                    let text = text.filter(|t| doubt.is_none() && !t.is_empty())?;
                    Some(Some(text))
                }
            }
        };
        let (group, artifact, version) = (read(&d.group), read(&d.artifact), read(&d.version));
        self.from.take();
        let line = match &d.artifact {
            Named::Given(_, line) => *line,
            _ => d.line,
        };
        let named = p.named && p.placed == Placed::Known;
        let says = matches!(d.artifact, Named::Given(..) | Named::Open);
        let own = match &d.artifact {
            Named::Its => true,
            Named::Given(v, _) => by_name(v) == Some(false),
            Named::Open => false,
        };
        Found {
            name: d.name.clone(),
            says,
            lost: group.is_none(),
            doubt: false,
            guess: own && !named || open.get(),
            artifact: match artifact {
                Some(Some(a)) => Some(a),
                Some(None) => Some(p.name.clone()),
                None => None,
            },
            group: group.flatten(),
            open: version.is_none(),
            version: version.flatten(),
            sure,
            script: s,
            line,
        }
    }

    /// The value `v` with the names of the projects in it: `of`, and the root;
    /// `plain` is what `name` alone is. `None` when it has one that is not known.
    pub(super) fn with_names(
        &self,
        of: Option<&Project>,
        v: &Val,
        plain: Option<&str>,
    ) -> Option<Val> {
        let Val::Lit { text, interp: true } = v else {
            return Some(v.clone());
        };
        step(text.len());
        let mut out = String::new();
        let mut rest = text.as_str();
        while let Some(at) = rest.find('$') {
            out.push_str(rest.get(..at)?);
            rest = rest.get(at + 1..)?;
            let word = |c: char| c.is_alphanumeric() || c == '_';
            let (expr, after) = match rest.strip_prefix('{') {
                Some(r) => r.split_once('}')?,
                None => {
                    let end = rest.find(|c| !word(c)).unwrap_or(rest.len());
                    // Groovy reads `$project.name` as one, and Kotlin does not.
                    let long = ["project.name", "rootProject.name"];
                    if long.iter().any(|l| rest.starts_with(l)) {
                        return None;
                    }
                    rest.split_at(end)
                }
            };
            let low = [".lowercase()", ".toLowerCase()"];
            let bare = low.iter().find_map(|l| expr.trim().strip_suffix(l));
            let whose = match bare.unwrap_or(expr.trim()) {
                "project.name" => Some(of),
                "rootProject.name" => Some(of.and_then(|p| self.root_project(&p.root))),
                _ => None,
            };
            let name = match (whose, plain) {
                (Some(p), _) => Some(p.filter(|p| p.named)?.name.as_str()),
                (None, plain) if bare.unwrap_or(expr.trim()) == "name" => Some(plain?),
                _ => None,
            };
            match name {
                Some(name) => match bare {
                    Some(_) => out.push_str(&name.to_lowercase()),
                    None => out.push_str(name),
                },
                None if rest.starts_with('{') => out.push_str(&format!("${{{expr}}}")),
                None => out.push_str(&format!("${expr}")),
            }
            rest = after;
        }
        out.push_str(rest);
        Some(Val::Lit {
            text: out,
            interp: true,
        })
    }

    /// The name that the scripts give the archives of `p`, and whether they do so
    /// for certain.
    fn archives_name(&self, p: &Project) -> Option<(String, bool)> {
        let (all, _, over) = self.declared(p, |f| &f.archives);
        let sure = !over && all.iter().all(|(.., sure)| *sure);
        let (from, s, d, _) = all.last()?;
        // Its value is no name of archives again.
        match &d.artifact {
            Named::Given(v, _) if by_name(v) != Some(true) => {
                let name = self.named_of(p, from, *s, d, true).artifact?;
                Some((name, sure))
            }
            _ => None,
        }
    }

    /// Whether `p`, for which no publication was found, is known to have none: all
    /// of its build is read, and so is each block for publications of it. `held`:
    /// one is read whose condition does not hold for it; then what the plugins do
    /// that are not known does not count.
    pub(super) fn has_none(&self, p: &Project, held: bool) -> bool {
        let read = |o: &HashSet<String>| !o.contains(&p.root);
        let read = self.opaque.as_ref().is_some_and(read) && !self.noted.contains(&p.script);
        let read = read && self.declares.contains(&p.root);
        held || read
    }

    /// [`Self::bare`], kept for each build.
    pub(super) fn bare_of(&self, root: &str) -> std::rc::Rc<Vec<Project>> {
        if let Some(had) = self.bares.borrow().get(root) {
            return std::rc::Rc::clone(had);
        }
        let all = std::rc::Rc::new(self.bare(root));
        let kept = std::rc::Rc::clone(&all);
        self.bares.borrow_mut().insert(root.to_string(), kept);
        all
    }

    /// The projects of the build `root` that have no script here, when the
    /// settings name them for certain.
    pub(super) fn bare(&self, root: &str) -> Vec<Project> {
        let Some(l) = self.layout(root) else {
            return Vec::new();
        };
        let names_read = l.renames.is_none();
        let known = l.sure_paths().take(MAX_BARE);
        let known = known.filter(|path| {
            step(1);
            !self
                .by_path
                .contains_key(&(root.to_string(), path.to_string()))
        });
        let mut out: Vec<Project> = Vec::new();
        for path in known {
            let at = self.at_path(root, path);
            if at.project.is_some() {
                continue;
            }
            let renamed = self.settings_facts(root).into_iter();
            let mut renamed = renamed.flat_map(|f| &f.renames);
            let renamed = renamed.find(|(p, ..)| p == path).map(|(_, n, _)| n.clone());
            let leaf = path.rsplit(':').next().unwrap_or("").to_string();
            out.push(Project {
                dir: at.dir,
                root: root.to_string(),
                path: path.to_string(),
                name: renamed.unwrap_or(leaf),
                named: names_read,
                names_read,
                placed: Placed::Known,
                ..Project::none()
            });
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        out
    }
}

/// The parameters around the publication `d` that its names are made with.
fn bound(f: &Facts, d: &Declared) -> Vec<String> {
    let all = [&d.group, &d.artifact, &d.version];
    let texts = all.into_iter().filter_map(|n| match n {
        Named::Given(Val::Lit { text, .. } | Val::Ref(text) | Val::Computed(text), _) => Some(text),
        _ => None,
    });
    let words = texts.flat_map(|t| super::idents_of(t));
    let words = words.filter(|w| f.values.binds(w, d.at));
    words.map(str::to_string).collect()
}

/// Whether the value is the name of the archives of the project (`true`) or of
/// the project itself (`false`); `name` alone is that of the publication.
fn by_name(v: &Val) -> Option<bool> {
    let text = match v {
        Val::Ref(r) | Val::Computed(r) => r.as_str(),
        Val::Lit { .. } => return None,
    };
    let raw = text;
    let text = text.strip_prefix("project.").unwrap_or(text);
    match text.trim_end_matches("()").trim_end_matches(".get") {
        "" => None,
        "name" if text != raw => Some(false),
        "archivesBaseName" | "base.archivesName" => Some(true),
        _ => None,
    }
}
