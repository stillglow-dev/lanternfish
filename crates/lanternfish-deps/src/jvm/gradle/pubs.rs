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
const MAX_BARE: usize = 2_000;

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
    /// It makes none, and gives a name to those that are there.
    pub(super) changes: bool,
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
    /// `None`: it is not known.
    pub(super) artifact: Option<String>,
    pub(super) version: Option<String>,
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
    /// Take what a later block of the same publication says.
    fn change(&mut self, new: Found) {
        let both = self.sure && new.sure;
        if new.says {
            self.guess = new.guess;
            // One that need not run leaves the name open.
            let same = self.artifact == new.artifact;
            self.artifact = new.artifact.filter(|_| both || same);
            (self.script, self.line) = (new.script, new.line);
        } else if new.artifact.is_none() {
            self.artifact = None;
        }
        self.lost |= new.lost;
        if new.group.is_some() && new.group != self.group {
            if !both {
                self.artifact = None;
            }
            self.group = new.group;
        }
        self.version = new.version.or(self.version.take());
        self.says |= new.says;
        self.sure |= new.sure;
    }
}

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
        let around = blocks.iter().rev().find(|b| !is_control(&b.name));
        let named = word > 1 && p(word - 1, '.') && self.toks[word - 2].is_id("publications");
        if !(named || around.is_some_and(|b| b.name == "publications" || b.name == "container")) {
            return;
        }
        const FINDS: &[&str] = &[
            "all",
            "configureEach",
            "existing",
            "findByName",
            "getByName",
            "getting",
            "matching",
            "named",
            "withType",
        ];
        let changes = FINDS.contains(&called.as_str());
        const MAKES: &[&str] = &["create", "maybeCreate", "register"];
        let name = match MAKES.contains(&called.as_str()) {
            true => self.toks.get(word..close).and_then(|all| {
                let s = all.iter().find(|t| t.kind == Kind::Str)?;
                super::plain_str(s)
            }),
            false => (!changes && !["creating", "registering"].contains(&called.as_str()))
                .then(|| called.clone()),
        };
        let to = blocks.iter().enumerate().rev().find_map(|(k, b)| {
            let on = b.name == "publishing" || b.name == "publications";
            let word = self.callee(b.at).filter(|_| on)?;
            self.receiver(word, blocks.get(..k)?)
        });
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
            conds: self.conds(i),
            group: Named::Its,
            artifact: Named::Its,
            version: Named::Its,
            changes,
        };
        // `withType<MavenPublication>().configureEach {`.
        let mut open = close + 1;
        for _ in 0..4 {
            if p(open, '.') && self.tok(open + 1).is_some_and(|t| t.kind == Kind::Ident) {
                open += 2;
            }
        }
        if p(open, '{') {
            self.names_in(open, &mut found);
        }
        let set = [&found.group, &found.artifact];
        if changes && set.iter().all(|n| matches!(n, Named::Its)) {
            return;
        }
        match self.f.pubs.len() {
            0..MAX_PUBS => self.f.pubs.push(found),
            _ => self.f.pubs_over = true,
        }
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
                    false => other = close,
                }
            } else if t.is_id("if") {
                branch = branch.max(logical_end(self.toks, self.m, k, false));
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
                false => Named::Given(val_of(value), t.line),
            };
            k += 1;
        }
    }
}

impl Gradle<'_> {
    /// The publications that scripts declare for `p`, and whether there are some
    /// whose condition does not hold for it.
    pub(super) fn found(&self, p: &Project) -> (Vec<Found>, bool) {
        let (all, held, over) = self.declared(p, |f| &f.pubs);
        let mut open = over;
        let mut out: Vec<Found> = Vec::new();
        for (from, s, d, sure) in all {
            if d.changes {
                open = true;
                continue;
            }
            let new = self.named_of(p, from, s, d, sure);
            // The same one again: what the last block says counts.
            let same = |f: &&mut Found| f.name.is_some() && f.name == new.name;
            match out.iter_mut().find(same) {
                Some(have) => have.change(new),
                None => out.push(new),
            }
        }
        if open {
            for f in &mut out {
                f.artifact = None;
            }
        }
        (out, held)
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
        let own = self.places.applies.get(p.script).into_iter().flatten();
        let own = std::iter::once(p.script).chain(own.copied());
        let own = own.chain(p.conventions.iter().copied());
        let mut own: Vec<(&Project, usize)> = own.map(|s| (p, s)).collect();
        // The convention scripts run before the rest of the script.
        own.rotate_right(p.conventions.len());
        let given = self.publishers.get(&p.root).into_iter().flatten();
        let given = given.filter_map(|&(q, s)| Some((self.projects.get(q)?, s)));
        let mut seen: HashSet<(usize, usize, usize)> = HashSet::new();
        // A block for others runs before the scripts of these.
        for (from, s) in given.chain(own) {
            let Some(f) = self.scripts.get(s).map(|s| &s.facts) else {
                continue;
            };
            over |= f.pubs_over;
            for (n, d) in of(f).iter().enumerate() {
                step(1);
                // Of more than these it is not known whose they are.
                let left = self.looks.get();
                if left == 0 {
                    return (Vec::new(), false, true);
                }
                self.looks.set(left - 1);
                let own = std::ptr::eq(from, p);
                let mut sure = !(d.for_unknown || own && p.maybe.contains(&s));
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
                if seen.insert((s, n, from.script)) {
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
                    let plain = d.changes && !matches!(d.artifact, Named::Its) && d.name.is_none();
                    let v = &self.with_names(of, v, plain)?;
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
                        None => self.resolve_val(of?, v).ok(),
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
            guess: own && !named || open.get(),
            // Of a group that is not known the package can be any.
            artifact: match (&group, artifact) {
                (Some(_), Some(Some(a))) => Some(a),
                (Some(_), Some(None)) => Some(p.name.clone()),
                _ => None,
            },
            group: group.flatten(),
            version: version.flatten(),
            sure,
            script: s,
            line,
        }
    }

    /// The value `v` with the names of the projects in it: `of`, which `name`
    /// alone is too when it is `plain`, and the root. `None` when it has one that is
    /// not known.
    fn with_names(&self, of: Option<&Project>, v: &Val, plain: bool) -> Option<Val> {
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
                "name" if plain => Some(of),
                "rootProject.name" => Some(of.and_then(|p| self.root_project(&p.root))),
                _ => None,
            };
            match whose {
                Some(p) => {
                    let name = &p.filter(|p| p.named)?.name;
                    match bare {
                        Some(_) => out.push_str(&name.to_lowercase()),
                        None => out.push_str(name),
                    }
                }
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

    /// Whether `p`, which has a plugin that publishes, is known to publish nothing:
    /// all of its build is read, some script there declares a publication, and
    /// none is for `p`.
    pub(super) fn has_none(&self, p: &Project) -> bool {
        let read = |o: &HashSet<String>| !o.contains(&p.root);
        let all = std::iter::once(p.script).chain(p.conventions.iter().copied());
        let block = |s: usize| {
            let f = self.scripts.get(s).map(|s| &s.facts);
            f.is_some_and(|f| f.publishing_block)
        };
        self.opaque.as_ref().is_some_and(read)
            && !self.noted.contains(&p.script)
            && !all.into_iter().any(block)
            && self.declares.contains(&p.root)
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
