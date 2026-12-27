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
use super::coords::{Mark, When};
use super::holder::Level;
use super::places::is_control;
use super::{
    Block, Facts, Gradle, Kind, Names, Placed, Project, Scanner, Site, Spread, Targets, Val,
    logical_end, val_of,
};
use crate::work::step;

/// Most publications that are read of one script.
const MAX_PUBS: usize = 64;

/// Most projects without a script that are looked at for them, in one build.
pub(in crate::jvm) const MAX_BARE: usize = 2_000;

/// Most calls in a row behind a function that gives publications.
const MAX_CHAIN: usize = 8;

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
    /// Something of publications that is not read: there can be any others.
    unread: bool,
    /// See [`super::holder::Holder::named`].
    named: bool,
    /// Only those that are there by then: `publications.each { ... }`.
    now: bool,
    /// `publications { each { ... } }` of Groovy: also those that are made later, and of
    /// one that is registered it is not known whether it comes first.
    odd: bool,
    /// When it runs in its script, for the projects that it is for.
    when: When,
    /// See [`super::coords::Lates::mixed`].
    mixed: Option<(usize, usize)>,
    /// It is made when something asks for it: `register`.
    lazy: bool,
    /// It is made by `register`.
    registers: bool,
    /// It is a name of the archives, and no publication.
    archives: bool,
    /// The id of the plugin that the project registers there.
    marker: Option<super::gradle_reach::Named>,
}

impl Declared {
    /// Whether it makes a publication, or something that is not read can do so.
    pub(super) fn makes(&self) -> bool {
        !self.changes || self.unread
    }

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

/// What [`Gradle::declared`] finds.
#[derive(Clone, Copy)]
struct Said<'g> {
    /// The project of the script, and the script.
    from: &'g Project,
    script: usize,
    d: &'g Declared,
    /// It is for the project for certain.
    sure: bool,
    /// When it runs, when that is known.
    mark: Option<Mark<'g>>,
}

/// Where a publication is made.
enum At<'g> {
    /// By a plugin.
    Plugin,
    /// By a script, there; `None`: it is not known when. With `true` it is one that is
    /// registered, and made at some time after that.
    Mark(Option<Mark<'g>>, bool),
}

/// Most of them that are put in their order for one project. With more no name is
/// known.
const MAX_ORDER: usize = 64;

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
            let same = self.artifact == new.artifact && !self.guess;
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

/// The functions that make one.
const MAKES: &[&str] = &["create", "maybeCreate", "register"];

/// Those that are for the ones which are there, and for none that is made later.
const NOW: &[&str] = &[
    "each",
    "eachWithIndex",
    "forEach",
    "forEachIndexed",
    "onEach",
];

/// Those that keep all that they are called on.
const WHOLE: &[&str] = &[
    "all",
    "also",
    "apply",
    "asList",
    "configure",
    "configureEach",
    "each",
    "eachWithIndex",
    "forEach",
    "forEachIndexed",
    "get",
    "let",
    "onEach",
    "run",
    "tap",
    "toList",
    "whenObjectAdded",
    "with",
    "withType",
];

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
            // The bracket around it that is one of a call.
            let mut open = None;
            let mut next = self.up.get(i).copied();
            while let Some(k) = next.filter(|&k| k != super::NO_MATCH && p(k, '(')) {
                step(1);
                (open, next) = (Some(k), self.up.get(k).copied());
                let word = k.checked_sub(1).and_then(|k| self.tok(k));
                if word.is_some_and(|t| t.kind != Kind::Punct) {
                    break;
                }
            }
            let close = open.and_then(|o| self.m.get(o).copied());
            (
                open.and_then(|o| o.checked_sub(1)),
                close.filter(|&c| c > i),
            )
        };
        // `publications.x(MavenPublication)` with something else than a name for `x`.
        let odd = |s: &mut Self| {
            let held = blocks.last().and_then(|b| b.holds.as_ref());
            if held.is_some_and(|h| h.level == Level::Publications) {
                s.unread(i, true, blocks);
            }
        };
        let (Some(word), Some(close)) = (word, end.take()) else {
            return;
        };
        let Some(called) = self.tok(word).filter(|t| t.kind != Kind::Punct) else {
            return odd(self);
        };
        let called = called.text.clone();
        // In a `publications` block, or behind that word.
        let Some(of) = self.container(word, blocks) else {
            // One that is made, or found, in another way.
            let by = ["creating", "registering"].contains(&called.as_str());
            let makes = by || MAKES.contains(&called.as_str());
            if makes || FINDS.contains(&called.as_str()) {
                self.unread(word, makes, blocks);
            }
            return;
        };
        let changes = FINDS.contains(&called.as_str());
        // `x(MavenPublication) {` of Groovy makes one with any name; another function of
        // that type does something that is not known.
        let any = !self.kotlin && self.toks[i - 1].is_p('(');
        let by = ["creating", "registering"].contains(&called.as_str());
        if !(changes || any || by || MAKES.contains(&called.as_str())) {
            return self.unread(word, false, blocks);
        }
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
        // Without its bracket the call has nothing behind it that is read.
        let end = match close {
            super::NO_MATCH => word + 1,
            _ => close + 1,
        };
        self.declare(word, end, (name, changes, some), of, blocks);
    }

    /// Keep what the block at `i` says of publications that are there without the
    /// word `MavenPublication`: `publications { x { ... } }`, `all { ... }`.
    pub(super) fn changed(&mut self, i: usize, blocks: &[Block]) {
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
        let called = called.text.clone();
        let other = ["afterEvaluate", "publications"].contains(&called.as_str());
        if is_control(&called) || other {
            return;
        }
        let Some(of) = self.container(word, blocks) else {
            return;
        };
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
            return self.unread(word, false, blocks);
        }
        let some = name.is_none() && BY_NAME.contains(&called.as_str());
        self.declare(word, i, (name, true, some), of, blocks);
    }

    /// Keep the publication that is made or changed by the word at `word`, whose
    /// call ends before `open`. `what`: its name, whether it changes one that is
    /// there, and whether it is not known which.
    fn declare(
        &mut self,
        word: usize,
        mut open: usize,
        (name, changes, mut some): (Option<String>, bool, bool),
        (to, named): (Targets, bool),
        blocks: &[Block],
    ) {
        let p = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
        const ODD: &[&str] = &["each", "eachWithIndex", "findAll"];
        let odd = !self.kotlin && !(word > 0 && p(word - 1, '.'));
        let odd = odd && ODD.iter().any(|w| self.toks[word].is_id(w));
        let mut found = Declared {
            at: word,
            line: self.toks.get(word).map_or(1, |t| t.line),
            name,
            for_unknown: matches!(to, Targets::Unknown),
            names: self.names_around(blocks, &to),
            when: self.when(blocks, &to),
            mixed: self.mixed_in(blocks, &to),
            to: match to {
                Targets::These(all) => all,
                _ => Vec::new(),
            },
            conds: self.conds(open.max(word + 1) - 1),
            group: Named::Its,
            artifact: Named::Its,
            version: Named::Its,
            changes,
            unread: false,
            named,
            now: NOW.iter().any(|w| self.toks[word].is_id(w)) && !odd,
            odd,
            lazy: self.is_lazy(word, blocks),
            registers: ["register", "registering"]
                .iter()
                .any(|w| self.toks[word].is_id(w)),
            archives: false,
            marker: None,
        };
        // `withType<MavenPublication>().configureEach {`, `.matching { ... }.all {`.
        let mut endless = false;
        // A call without its other bracket, to which the rest of the script can belong.
        let mut unclosed = false;
        for n in 0..=MAX_CHAIN {
            let Some(next) = self
                .tok(open + 1)
                .filter(|t| p(open, '.') && t.kind == Kind::Ident)
            else {
                break;
            };
            if n == MAX_CHAIN {
                (some, endless) = (true, true);
                break;
            }
            let filter = FILTERS.contains(&next.text.as_str());
            // One that is not known can pick some.
            some |= filter || !WHOLE.contains(&next.text.as_str());
            found.now |= NOW.contains(&next.text.as_str()) && !odd;
            open += 2;
            for bracket in ['(', '{'] {
                let close = self.m.get(open).copied();
                let end = close.filter(|&c| c != super::NO_MATCH && c > open);
                // `.find { it.name == 'x' }.with {`: the last block says the names.
                let more = some && end.is_some_and(|c| p(c + 1, '.'));
                if p(open, bracket) && (bracket == '(' || filter || more) {
                    unclosed |= end.is_none();
                    open = end.map_or(self.toks.len(), |c| c + 1);
                }
            }
        }
        // What a function or a closure does that it is handed is not looked for.
        let handed = unclosed || self.hands_on(word, open);
        if p(open, '{') {
            self.names_in(open, &mut found);
            let end = self.m.get(open).copied().unwrap_or(usize::MAX);
            self.f.elements.push((open, end));
            if odd && self.toks[word].is_id("each") {
                self.f.scripts.push(open);
            }
        }
        if endless {
            self.unread(word, false, blocks);
        }
        if handed {
            (found.group, found.artifact, found.version) = (Named::Open, Named::Open, Named::Open);
        }
        let parts = [&mut found.group, &mut found.artifact, &mut found.version];
        for part in parts
            .into_iter()
            .filter(|n| some && !matches!(n, Named::Its))
        {
            *part = Named::Open;
        }
        // See `Scanner::bound_to`: that is the version of the project.
        if odd && self.toks[word].is_id("each") {
            found.version = Named::Its;
        }
        // One that is named is there, whatever is said of it.
        if found.says_nothing() && changes && found.name.is_none() {
            return;
        }
        self.keep(found, blocks);
    }

    /// Whether one of the calls from the word at `word` up to `end` is given something
    /// beside a name and a type, which then runs for the publications.
    fn hands_on(&self, word: usize, end: usize) -> bool {
        let p = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
        // `MavenPublication::class.java`, `org.gradle.api.publish.maven.MavenPublication`.
        let is_type = |all: &[super::Tok]| {
            let of_type = |t: &super::Tok| {
                step(1);
                t.kind == Kind::Ident || t.is_p('.') || t.is_p(':')
            };
            let class = |t: &super::Tok| t.text.ends_with("Publication");
            all.iter().all(of_type) && all.iter().any(class)
        };
        let mut k = word;
        while k < end {
            step(1);
            let close = self.m.get(k).copied().filter(|&c| c > k && c < end);
            let Some(close) = close.filter(|_| p(k, '(')) else {
                k = close.unwrap_or(k) + 1;
                continue;
            };
            let called = k.checked_sub(1).and_then(|k| self.before_type(k));
            let name = called.map_or("", |k| self.toks[k].text.as_str());
            // Those that are told a name first.
            let named = BY_NAME.contains(&name) || MAKES.contains(&name);
            let filter = FILTERS.contains(&name);
            let args = super::split_commas(self.toks.get(k + 1..close).unwrap_or(&[]));
            let mut rest = args.iter().skip(usize::from(named));
            if !filter && rest.any(|a| !a.is_empty() && !is_type(a)) {
                return true;
            }
            k = close + 1;
        }
        // `publications.all this.&f`.
        let last = end.checked_sub(1).and_then(|k| self.tok(k));
        let next = self
            .tok(end)
            .filter(|t| t.kind == Kind::Ident && !super::is_keyword(&t.text));
        !self.kotlin && next.is_some_and(|n| last.is_some_and(|l| l.line == n.line))
    }

    /// Keep what the word at `i` does with all publications when no block shows it:
    /// `publications.all(f)`, `publications.add(x)`, `publications { make("x") }`.
    pub(super) fn called_there(&mut self, i: usize, blocks: &[Block]) {
        // Those that change none.
        const READS: &[&str] = &[
            "any",
            "asMap",
            "assert",
            "check",
            "collect",
            "contains",
            "count",
            "error",
            "findAll",
            "filter",
            "getAsMap",
            "getNames",
            "isEmpty",
            "isNotEmpty",
            "iterator",
            "map",
            "names",
            "none",
            "print",
            "println",
            "project",
            "require",
            "size",
            "stream",
            "whenObjectRemoved",
        ];
        let v = super::rule::View {
            toks: self.toks,
            m: self.m,
            kotlin: self.kotlin,
        };
        // `c: PublicationContainer`, `PublicationContainer c`.
        if v.id(i, "PublicationContainer") {
            let near = match i > 1 && v.p(i - 1, ':') {
                true => i - 2,
                false => i + 1,
            };
            let name = self.tok(near).filter(|t| t.kind == Kind::Ident).cloned();
            self.containers.extend(name.map(|t| t.text));
            return;
        }
        if v.id(i, "publications") || v.id(i, "getPublications") {
            // `def c = publishing.publications`.
            let end = if v.p(i + 1, '(') { i + 3 } else { i + 1 };
            let whole = !['.', '{', '[', '(', '?', '!'].iter().any(|&c| v.p(end, c));
            let first = v.chain_start(i);
            let made = first
                .checked_sub(2)
                .filter(|_| whole && v.p(first - 1, '='));
            let made = made.map(|k| if k > 1 && v.p(k - 1, ':') { k - 2 } else { k });
            let name = made.and_then(|k| self.tok(k)).cloned();
            self.containers.extend(name.map(|t| t.text));
        }
        // `publications += x`, `publications << x`.
        if v.id(i, "publications") {
            let adds = v.p(i + 1, '+') && v.p(i + 2, '=') || v.p(i + 1, '<') && v.p(i + 2, '<');
            if adds {
                self.unread(i, true, blocks);
            }
            return;
        }
        let dot = i > 0 && v.p(i - 1, '.');
        let there = match dot {
            true => {
                let end = match i > 2 && v.p(i - 2, ')') {
                    true => v.pair(i - 2).and_then(|o| o.checked_sub(1)),
                    false => i.checked_sub(2),
                };
                end.is_some_and(|k| v.id(k, "publications") || v.id(k, "getPublications"))
            }
            false => {
                let held = blocks.last().and_then(|b| b.holds.as_ref());
                held.is_some_and(|h| h.level == Level::Publications) && v.begins(i)
            }
        };
        let word = v.text(i);
        if !there || is_control(word) || super::is_keyword(word) || READS.contains(&word) {
            return;
        }
        // What takes some away leaves the others open.
        let mut takes = ["clear", "remove", "retain"].iter();
        if takes.any(|w| word.starts_with(w)) && (v.p(i + 1, '{') || v.called(i)) {
            return self.unread(i, false, blocks);
        }
        // The end of the call; a block behind it is looked at by itself.
        let end = match v.pair(i + 1).filter(|&c| v.p(i + 1, '(') && c > i) {
            Some(close) => close + 1,
            None if v.p(i + 1, '{') || !v.called(i) => return,
            None => i + 1,
        };
        let args = self.toks.get(i..end).unwrap_or(&[]);
        step(args.len());
        if v.p(end, '{') || args.iter().any(|t| t.is_id("MavenPublication")) {
            return;
        }
        let of_ivy = args.iter().any(|t| t.is_id("IvyPublication"));
        if of_ivy {
            return;
        }
        if !FINDS.contains(&word) {
            return self.unread(i, true, blocks);
        }
        if let Some(of) = self.container(i, blocks).filter(|_| self.hands_on(i, end)) {
            let name = match BY_NAME.contains(&word) {
                true => args
                    .iter()
                    .find(|t| t.kind == Kind::Str)
                    .and_then(super::plain_str),
                false => None,
            };
            let some = name.is_none() && BY_NAME.contains(&word);
            self.declare(i, end, (name, true, some), of, blocks);
        }
    }

    fn keep(&mut self, mut found: Declared, blocks: &[Block]) {
        let to = match (found.for_unknown, found.to.is_empty()) {
            (true, _) => Targets::Unknown,
            (_, true) => Targets::Own,
            _ => Targets::These(found.to.clone()),
        };
        self.needs(blocks, &to, &mut found.conds);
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
        let first = self.before(i - 1).map(|(from, _)| from);
        let first = first.unwrap_or_else(|| v.chain_start(i));
        let starts = v.begins(first) || first > 0 && v.after_head(first - 1);
        if !starts {
            return;
        }
        step(i - first);
        // What a block of a publication says is read with that.
        let inside = self.f.elements.iter().rev().take(MAX_CHAIN);
        let holder = (first..i).find(|&k| v.id(k, "publications"));
        let element = inside.clone().find(|&&(from, to)| from < i && i < to);
        if let Some(&(from, _)) = element.filter(|_| holder.is_none()) {
            let own = v.text(first);
            let own = own == "it" || own == "this" || self.has_parameter(from, own);
            if own && first + 2 == i {
                return;
            }
        }
        let of = match holder {
            Some(k) => self.held_up_to(first, k, blocks),
            None => blocks.last().and_then(|b| b.holds.clone()),
        };
        let of = of.filter(|h| h.level == Level::Publications);
        // Where the way to the publication starts.
        let (from, to, named) = match (of, holder) {
            (Some(h), Some(k)) => (k + 1, h.to, h.named),
            (Some(h), None) => (first, h.to, h.named),
            (None, _) => {
                // A property of the project or of something else can have the name.
                const OTHER: &[&str] = &["ext", "extra", "project", "rootProject", "this"];
                let of_other = OTHER.iter().any(|w| v.id(first, w)) && holder.is_none();
                // A task and many others have a version.
                let typed = (first..i).any(|k| v.id(k, "MavenPublication"));
                let other = word.to_lowercase().ends_with("version") && !typed;
                if !(of_other || other) {
                    self.unread(i, false, blocks);
                }
                return;
            }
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
        let line = self.toks[i].line;
        let given = match value.filter(|v| !v.is_empty() && !some) {
            None => Named::Open,
            Some(value) => Named::Given(super::value_of(value), line),
        };
        let mut found = Declared {
            at: i,
            line,
            name,
            for_unknown: matches!(to, Targets::Unknown),
            names: self.names_around(blocks, &to),
            when: self.when(blocks, &to),
            mixed: self.mixed_in(blocks, &to),
            to: match to {
                Targets::These(all) => all,
                _ => Vec::new(),
            },
            conds: self.conds(i),
            group: Named::Its,
            artifact: Named::Its,
            version: Named::Its,
            changes: true,
            unread: false,
            named,
            now: true,
            odd: false,
            lazy: false,
            registers: false,
            archives: false,
            marker: None,
        };
        *match word.trim_start_matches("set").to_lowercase().as_str() {
            "artifactid" => &mut found.artifact,
            "groupid" => &mut found.group,
            _ => &mut found.version,
        } = given;
        self.keep(found, blocks);
    }

    /// Keep that a name is given at `i` in a block that is not known to be the one of a
    /// publication: `with(publications["m"] as MavenPublication) { artifactId = "z" }`.
    pub(super) fn loose_name(&mut self, i: usize, blocks: &[Block]) {
        const WORDS: &[&str] = &["artifactId", "groupId", "setArtifactId", "setGroupId"];
        let v = super::rule::View {
            toks: self.toks,
            m: self.m,
            kotlin: self.kotlin,
        };
        if !WORDS.contains(&v.text(i)) || i == 0 || v.p(i - 1, '.') {
            return;
        }
        let sign = v.p(i + 1, '=') && !v.p(i + 2, '=') || v.p(i + 2, '=') && v.p(i + 1, '+');
        let starts = v.begins(i) || v.after_head(i - 1);
        if !starts || !(sign || v.called(i)) {
            return;
        }
        if !blocks.iter().any(|b| self.is_element(b)) {
            self.unread(i, false, blocks);
        }
    }

    /// What is said at `at` of the projects that `blocks` are for.
    fn said(&self, at: usize, blocks: &[Block]) -> Declared {
        let to = self.targets(blocks);
        Declared {
            at,
            line: self.toks.get(at).map_or(1, |t| t.line),
            name: None,
            for_unknown: matches!(to, Targets::Unknown),
            names: self.names_around(blocks, &to),
            when: self.when(blocks, &to),
            mixed: self.mixed_in(blocks, &to),
            to: match to {
                Targets::These(all) => all,
                _ => Vec::new(),
            },
            conds: self.conds(at),
            group: Named::Its,
            artifact: Named::Its,
            version: Named::Its,
            changes: false,
            unread: false,
            named: false,
            now: false,
            odd: false,
            lazy: false,
            registers: false,
            archives: false,
            marker: None,
        }
    }

    /// The same of the plugins that these register, also in the block of another
    /// project: `project(":x").gradlePlugin { ... }`.
    fn said_of_plugins(&self, at: usize, blocks: &[Block]) -> Declared {
        // The words that the way to the plugins of a project can go on with.
        const WAY: &[&str] = &[
            "configure",
            "extensions",
            "getExtensions",
            "gradlePlugin",
            "the",
        ];
        let of = blocks.iter().enumerate().rev().find_map(|(k, b)| {
            step(1);
            let word = self.called(b.at).filter(|&w| w > 1)?;
            let dot = Some(word - 1).filter(|&d| self.toks[d].is_p('.'))?;
            let around = blocks.get(..k)?;
            let Some((from, _)) = self.before(dot) else {
                return Some(Targets::Unknown);
            };
            let is = |k: &usize| WAY.iter().any(|w| self.toks[*k].is_id(w));
            let way = (from..=word).find(is)?;
            Some(self.front(from, way, around))
        });
        let mut out = self.said(at, blocks);
        if let Some(to) = of.filter(|to| *to != self.targets(blocks)) {
            out.for_unknown = matches!(to, Targets::Unknown);
            out.names = self.names_around(blocks, &to);
            out.when = self.when(blocks, &to);
            out.mixed = self.mixed_in(blocks, &to);
            out.to = match to {
                Targets::These(all) => all,
                _ => Vec::new(),
            };
        }
        out
    }

    /// Keep the plugin `id` that the block at `i` registers.
    pub(super) fn marker(&mut self, i: usize, id: super::gradle_reach::Named, blocks: &[Block]) {
        let found = Declared {
            marker: Some(id),
            ..self.said_of_plugins(i, blocks)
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
        let mut found = self.said_of_plugins(i, blocks);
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

    /// The projects of whose publications the word at `word` is a function, and whether
    /// these are got by the word `publishing`, see [`super::holder::Holder::named`].
    fn container(&self, word: usize, blocks: &[Block]) -> Option<(Targets, bool)> {
        let dot = word.checked_sub(1).filter(|&d| self.toks[d].is_p('.'));
        let found = match dot {
            Some(dot) => self.held_before(dot, blocks),
            None => blocks.last().and_then(|b| b.holds.clone()),
        };
        // `container` is what a function of the build logic gets.
        let given = || {
            let last = blocks.iter().rev().find(|b| !is_control(&b.name));
            let is = dot.is_none() && last.is_some_and(|b| b.name == "container");
            is.then(|| (self.targets(blocks), false))
        };
        let found = found.filter(|h| h.level == Level::Publications);
        found.map(|h| (h.to, h.named)).or_else(given)
    }

    /// Keep that something at `at` is about publications in a way that is not read.
    /// `makes`: it is a call that makes one, and those that are there stay as they are.
    fn unread(&mut self, at: usize, makes: bool, blocks: &[Block]) {
        let mut found = self.said(at, blocks);
        let held = blocks.last().and_then(|b| b.holds.as_ref());
        let kept = blocks
            .iter()
            .any(|b| self.known.function_at(b.at).is_some());
        let to = match held {
            Some(h) => h.to.clone(),
            None if kept => Targets::Unknown,
            None => self.targets(blocks),
        };
        found.for_unknown = matches!(to, Targets::Unknown);
        found.when = self.when(blocks, &to);
        found.mixed = self.mixed_in(blocks, &to);
        found.to = match to {
            Targets::These(all) => all,
            _ => Vec::new(),
        };
        (found.unread, found.changes) = (true, !makes);
        self.keep(found, blocks);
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
        } else if v.id(i, "setArchivesBaseName") && v.p(i + 1, '(') {
            v.pair(i + 1).and_then(|c| self.toks.get(i + 2..c))
        } else {
            // Given in another way: `archivesBaseName += 'x'`, `archivesBaseName 'x'`,
            // `archivesName.convention("x")`, `setProperty("archivesBaseName", "x")`.
            let sign = ['+', '-'].iter().any(|&c| v.p(i + 1, c)) && v.p(i + 2, '=');
            let way = ["convention", "value", "unset", "setFrom"];
            let way = v.p(i + 1, '.') && way.iter().any(|w| v.id(i + 2, w));
            let plain = !self.kotlin && v.called(i) && v.begins(v.chain_start(i));
            let by_name = self.toks[i].kind == Kind::Str && i > 1 && {
                let index = v.p(i - 1, '[') && v.p(i + 1, ']') && v.p(i + 2, '=');
                v.p(i - 1, '(') && v.id(i - 2, "setProperty") || index && !v.p(i + 3, '=')
            };
            if !(sign || way || plain || by_name) {
                return;
            }
            None
        };
        // `val archivesName = ...` is a variable.
        let first = v.chain_start(i);
        let to = self.targets(blocks);
        let found = Declared {
            at: i,
            line: self.toks[i].line,
            name: None,
            for_unknown: matches!(to, Targets::Unknown) || !v.begins(first),
            names: self.names_around(blocks, &to),
            when: self.when(blocks, &to),
            mixed: self.mixed_in(blocks, &to),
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
            unread: false,
            named: false,
            now: false,
            odd: false,
            lazy: true,
            registers: false,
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
                // Of another publication, or of something else.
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
            } else if !self.kotlin && v.called(k) {
                self.toks
                    .get(k + 1..logical_end(self.toks, self.m, k + 1, true))
            } else {
                None
            };
            let starts = v.begins(first) || first > 0 && v.after_head(first - 1);
            // In a block in it (`pom { ... }`) it can be of something else.
            let inner = k < other;
            if !starts || inner && t.is_id("version") {
                k += 1;
                continue;
            }
            // `artifactId += "x"`.
            let Some(value) = value.filter(|v| !v.is_empty()) else {
                *set = Named::Open;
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
        let (mut all, held, mut over) = self.declared(p, |f| &f.pubs);
        // Those that a project above gets.
        if all.iter().any(|x| x.d.named) {
            all.retain_mut(|x| {
                let has = !x.d.named || self.has_publishing(p, x) != Some(false);
                over |= !has;
                has
            });
        }
        // What is not read can make some, or change those that are there.
        let mut more = all.iter().any(|x| x.d.unread);
        let leaks = self.leaks.contains(&(p.root.clone(), p.path.clone()));
        let unread = leaks || all.iter().any(|x| x.d.unread && x.d.changes);
        more |= leaks;
        let all = self.sorted(all, &mut over);
        let own = p.named.then_some(p.name.as_str());
        let mut out: Vec<Found> = Vec::new();
        // The place of each where it is made.
        let mut made: Vec<At<'_>> = Vec::new();
        // What counts for each publication from there on.
        let mut each: Vec<Said<'_>> = Vec::new();
        // Whether `a` runs before `b`: `None` when it is not known.
        let before = |a: &At<'_>, b: &At<'_>| match (a, b) {
            // The plugin makes its own when the project is read, whatever asks.
            (At::Plugin, _) | (_, At::Plugin) => Some(true),
            (At::Mark(a, _), At::Mark(b, _)) => {
                let first = self.in_order(a.as_ref()?, b.as_ref()?);
                first.map(|o| o == std::cmp::Ordering::Less)
            }
        };
        let start = |mut new: Found, at: &At<'_>, each: &[Said<'_>]| {
            // Its own block runs after these.
            let block = new.clone();
            (new.says, new.lost, new.doubt, new.open) = (false, false, false, false);
            (new.group, new.version) = (None, None);
            (new.artifact, new.guess) = (Some(p.name.clone()), own.is_none());
            // What they read is read when the publication is made.
            let all = each.iter().map(|e| {
                step(1);
                (e, self.named_of(p, e, true))
            });
            let all: Vec<_> = all.collect();
            for (e, one) in all.iter().filter(|(e, _)| !e.d.now) {
                new.change(one, own, false, e.sure);
            }
            new.change(&block, own, false, true);
            // One that can run after it changes it then.
            for (_, one) in all
                .iter()
                .filter(|(e, _)| before(&At::Mark(e.mark, false), at).is_none())
            {
                new.change(one, own, false, false);
            }
            new
        };
        // One is there that nothing which is read makes.
        let mut unsaid = false;
        let of_plugin = self.of_plugin(p);
        for x in all.iter().filter(|x| !x.d.unread) {
            let d = x.d;
            let new = self.named_of(p, x, false);
            // One of the plugin that is changed before the others are looked at.
            let is = |f: &&Found| f.name.is_some() && f.name == new.name;
            if d.changes
                && let Some(one) = of_plugin.iter().find(is)
                && !out.iter().any(|f| f.name == new.name)
            {
                out.push(start(one.clone(), &At::Plugin, &each));
                made.push(At::Plugin);
            }
            // The same one again: what the last block says counts.
            let same = |f: &Found| f.name.is_some() && f.name == new.name;
            match (out.iter().position(same), d.changes) {
                (Some(k), changes) => {
                    let sure = new.sure && before(&made[k], &At::Mark(x.mark, false)) == Some(true);
                    out[k].change(&new, own, !changes, sure);
                    out[k].sure |= new.sure;
                }
                (None, false) => {
                    out.push(start(new, &At::Mark(x.mark, false), &each));
                    made.push(At::Mark(x.mark, d.registers));
                }
                // One that a plugin makes, or that is not read; there can be more.
                (None, true) if new.name.is_some() && d.says_nothing() => unsaid = true,
                (None, true) if new.name.is_some() => {
                    let says = new.says;
                    let mut new = start(new, &At::Mark(x.mark, false), &each);
                    new.guess |= !says;
                    out.push(new);
                    made.push(At::Mark(x.mark, d.registers));
                    more = true;
                }
                (None, true) => {
                    for (have, at) in out.iter_mut().zip(&made) {
                        let open = d.odd && matches!(at, At::Mark(_, true));
                        let first = before(at, &At::Mark(x.mark, false)) == Some(true);
                        let sure = new.sure && first && !open;
                        have.change(&new, own, false, sure);
                    }
                    each.push(*x);
                }
            }
        }
        for new in of_plugin {
            if !out.iter().any(|f| f.name.is_some() && f.name == new.name) {
                out.push(start(new, &At::Plugin, &each));
            }
        }
        // Whatever is not read can give any of them another name.
        for f in out.iter_mut().filter(|_| unread) {
            (f.guess, f.doubt, f.open) = (true, true, true);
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
        if known && off.iter().any(|x| x.sure) {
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
            let by = markers.first().map(|x| (x.script, x.d.line));
            let root = || self.root_project(&p.root).map(|r| (r.script, 1));
            if let Some((s, line)) = by.or_else(root) {
                (main.script, main.line) = (s, line);
            }
        }
        if let Some(name) = self.prop(p, &["POM_ARTIFACT_ID"], true) {
            (main.artifact, main.says, main.guess) = (Some(name), true, false);
        }
        let mut out = vec![main];
        for Said {
            from,
            script: s,
            d,
            sure: always,
            ..
        } in markers
        {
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
        for (run, r) in runs.all.iter().enumerate() {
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
                    turn: self.turn_at(p, r),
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
                    out.push(Said {
                        from,
                        script: s,
                        d,
                        sure,
                        mark: self
                            .mark_in(p, run, d.at, Some(d.when))
                            .map(|m| m.mixed_or(d.mixed)),
                    });
                }
            }
        }
        (out, held, over)
    }

    /// Whether `p` has the extension `publishing` where `x` runs, when that can be the one
    /// of a project above; `None` when it is not known.
    fn has_publishing(&self, p: &Project, x: &Said<'_>) -> Option<bool> {
        const ID: &str = "maven-publish";
        let mut above = p.path.as_str();
        let mut other = false;
        while let Some((up, _)) = above.rsplit_once(':').filter(|_| above != ":") {
            step(1);
            above = if up.is_empty() { ":" } else { up };
            let q = self.by_path.get(&(p.root.clone(), above.to_string()));
            let q = q.and_then(|&q| self.projects.get(q));
            other |= q.is_some_and(|q| self.has_plugin(q, ID) != Some(false));
        }
        if !other {
            return Some(true);
        }
        match self.has_plugin(p, ID) {
            Some(true) => {}
            has => return has,
        }
        // It has it in the end: whether it is applied by then.
        self.applied_before(p, ID, x.mark.as_ref()?)
    }

    /// Fill [`Gradle::leaks`]. In Groovy `publishing` is a property, and a project
    /// without one has that of the next project above it with one.
    pub(super) fn index_leaks(&mut self) {
        let named = |s: &super::Script<'_>| s.facts.pubs.iter().any(|d| d.named);
        if !self.scripts.iter().any(named) {
            return;
        }
        let mut out = HashSet::new();
        let roots: HashSet<&String> = self.projects.iter().map(|p| &p.root).collect();
        let bare: Vec<_> = roots.into_iter().map(|r| self.bare_of(r)).collect();
        let all = self
            .projects
            .iter()
            .chain(bare.iter().flat_map(|b| b.iter()));
        for p in all.filter(|p| p.path != ":") {
            step(1);
            let (said, ..) = self.declared(p, |f| &f.pubs);
            let mut said = said.iter().filter(|x| x.d.named);
            if said.all(|x| self.has_publishing(p, x) != Some(false)) {
                continue;
            }
            let mut above = p.path.as_str();
            while let Some((up, _)) = above.rsplit_once(':').filter(|_| above != ":") {
                step(1);
                above = if up.is_empty() { ":" } else { up };
                out.insert((p.root.clone(), above.to_string()));
            }
        }
        // What was looked at for this is looked at again.
        self.looks.set(super::MAX_LOOKS);
        self.leaks = out;
    }

    /// The things in the order in which they run. Those whose order is not known stay as
    /// they are; [`Self::found`] asks for each two.
    fn sorted<'g>(&'g self, all: Vec<Said<'g>>, over: &mut bool) -> Vec<Said<'g>> {
        if all.len() > MAX_ORDER {
            *over = true;
            return all;
        }
        let mut out: Vec<Said<'g>> = Vec::with_capacity(all.len());
        for x in all {
            // Before the first one of the last that run after it.
            let after = |y: &Said<'g>| {
                let (Some(a), Some(b)) = (&x.mark, &y.mark) else {
                    return false;
                };
                self.in_order(a, b) == Some(std::cmp::Ordering::Less)
            };
            let behind = out.iter().rev().take_while(|y| after(y)).count();
            out.insert(out.len() - behind, x);
        }
        out
    }

    /// The publication `x` as one of `p`; `later`: it is read at some time after its
    /// place.
    fn named_of(&self, p: &Project, x: &Said<'_>, later: bool) -> Found {
        let Said {
            from,
            script: s,
            d,
            sure,
            ..
        } = *x;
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
            lazy: d.lazy || later,
            gives: None,
            vague: false,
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
                                let (name, sure) = self.archives_name(p, x.mark.as_ref())?;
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
    fn archives_name(
        &self,
        p: &Project,
        asks: Option<&super::coords::Mark<'_>>,
    ) -> Option<(String, bool)> {
        let (all, _, over) = self.declared(p, |f| &f.archives);
        let mut over = over;
        let all = self.sorted(all, &mut over);
        let last = all.last()?;
        // Each other one is before it, and it is before the publication that asks.
        let first = |x: &Said<'_>, of: Option<&super::coords::Mark<'_>>| {
            let order = x
                .mark
                .as_ref()
                .zip(of)
                .and_then(|(a, b)| self.in_order(a, b));
            order == Some(std::cmp::Ordering::Less)
        };
        let mut others = all.iter().take(all.len() - 1);
        let sure = !over && last.sure && others.all(|x| first(x, last.mark.as_ref()));
        let sure = sure && first(last, asks);
        // Its value is no name of archives again.
        match &last.d.artifact {
            Named::Given(v, _) if by_name(v) != Some(true) => {
                let name = self.named_of(p, last, false).artifact?;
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

    /// Whether the build `root` has more projects without a script than are looked at.
    pub(super) fn has_more_bare(&self, root: &str) -> bool {
        self.bare_of(root);
        self.more_bare.borrow().contains(root)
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
        let known = l.sure_paths().filter(|path| {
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
            // There are more: that is said of the root project.
            if out.len() == MAX_BARE {
                self.more_bare.borrow_mut().insert(root.to_string());
                break;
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
