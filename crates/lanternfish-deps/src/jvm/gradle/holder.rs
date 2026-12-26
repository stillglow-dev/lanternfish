//! Whose publications a block or a call is about.
//!
//! Scripts get at them in many ways: `publishing { ... }`,
//! `p.extensions.configure<PublishingExtension> { ... }`,
//! `the<PublishingExtension>().publications`, `(extensions.getByName("publishing") as
//! PublishingExtension).run { ... }`. All are a chain of calls: some projects, then
//! the extension, then its publications ([`Scanner::held_by`]). A chain that has one
//! of these words and is not understood is for projects that are not known.

use super::places::is_control;
use super::{Block, Kind, NO_MATCH, Scanner, Targets, Tok};
use crate::work::step;

/// What a block is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Level {
    /// The `publishing` of a project.
    Extension,
    /// Its publications.
    Publications,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Holder {
    pub(super) level: Level,
    pub(super) to: Targets,
    /// It is got by the word `publishing` in Groovy, which can be that of a project
    /// above when the project itself has none.
    pub(super) named: bool,
}

/// Functions whose block is about what they are called on.
const PASS: &[&str] = &["also", "apply", "invoke", "let", "run", "tap", "with"];

/// Functions that give an extension which they are told.
const GIVES: &[&str] = &[
    "configure",
    "extensions",
    "findByName",
    "findByType",
    "getAt",
    "getByName",
    "getByType",
    "getExtensions",
    "getPlugin",
    "convention",
    "the",
];

/// Most calls in a row that are looked at.
const MAX_LINKS: usize = 24;

/// Whether the token names the extension: `PublishingExtension`, `"publishing"`.
fn is_extension(t: &Tok) -> bool {
    t.is_id("PublishingExtension") || t.kind == Kind::Str && t.text == "publishing"
}

/// Whether what is in the block is of the same thing as what is around it.
fn is_passed(b: &Block) -> bool {
    const SAME: &[&str] = &["afterEvaluate", "beforeEvaluate", "projectsEvaluated"];
    is_control(&b.name) || SAME.contains(&b.name.as_str())
}

impl Scanner<'_> {
    /// The word that is called with the block at `i`, also with a type or with
    /// arguments: `configure<X>("x") {`.
    pub(super) fn called(&self, i: usize) -> Option<usize> {
        let mut k = i.checked_sub(1)?;
        if self.tok(k)?.is_p(')') {
            k = self.m.get(k).copied().filter(|&o| o < k)?.checked_sub(1)?;
        } else if self.tok(k)?.is_p(',') || self.tok(k)?.is_p('(') {
            // `configure(X, {`.
            k = self.up.get(i).copied().filter(|&o| o != NO_MATCH)?;
            k = k.checked_sub(1).filter(|&w| self.toks[w + 1].is_p('('))?;
        }
        self.before_type(k)
    }

    /// The word in front of the type that ends at `k`: `the<X>`; or `k`.
    pub(super) fn before_type(&self, k: usize) -> Option<usize> {
        if !self.tok(k)?.is_p('>') {
            return Some(k);
        }
        let mut open = 0usize;
        for at in (0..=k).rev() {
            step(1);
            let t = self.tok(at)?;
            if t.is_p('>') {
                open += 1;
            } else if t.is_p('<') {
                open = open.saturating_sub(1);
                if open == 0 {
                    return at.checked_sub(1);
                }
            } else if !(t.kind == Kind::Ident || [',', '.', '?', '*'].iter().any(|&c| t.is_p(c))) {
                return None;
            }
        }
        None
    }

    /// Whose publications the chain of calls up to the word `word` with what it is
    /// told is about; `None` when it is about none. `blocks`: those around it.
    pub(super) fn held_by(&self, word: usize, blocks: &[Block]) -> Option<Holder> {
        let from = match word
            .checked_sub(1)
            .filter(|&d| self.tok(d).is_some_and(|t| t.is_p('.')))
        {
            Some(dot) => self.before(dot).map(|(from, _)| from),
            None => Some(word),
        };
        let from = match from {
            Some(from) => from,
            // Too long, or with something in it that is no call.
            None => {
                let near = self.toks.get(word.saturating_sub(super::MAX_TYPE)..=word)?;
                let line = near.last()?.line;
                let own = near.iter().rev().take_while(|t| t.line == line);
                let mut own = own.filter(|t| is_extension(t) || t.is_id("publications"));
                let level = match own.next()?.is_id("publications") {
                    true => Level::Publications,
                    false => Level::Extension,
                };
                let to = Targets::Unknown;
                return Some(Holder {
                    level,
                    to,
                    named: false,
                });
            }
        };
        self.chain(from, self.after(word), blocks, 0)
    }

    /// [`Self::held_by`] for the expression that ends before the dot at `dot`.
    pub(super) fn held_before(&self, dot: usize, blocks: &[Block]) -> Option<Holder> {
        match self.before(dot) {
            Some((from, end)) => self.chain(from, end, blocks, 0),
            None => {
                let line = self.tok(dot)?.line;
                let near = self.toks.get(dot.saturating_sub(super::MAX_TYPE)..dot)?;
                let mut near = near.iter().rev().take_while(|t| t.line == line);
                near.any(|t| t.is_id("publications")).then_some(Holder {
                    level: Level::Publications,
                    to: Targets::Unknown,
                    named: false,
                })
            }
        }
    }

    /// The same for the expression from `from` with the word at `word`.
    pub(super) fn held_up_to(&self, from: usize, word: usize, blocks: &[Block]) -> Option<Holder> {
        self.chain(from, word + 1, blocks, 0)
    }

    /// The end of the word at `k` with its type and what it is told.
    fn after(&self, k: usize) -> usize {
        let p = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
        let mut end = k + 1;
        if p(end, '<') {
            let near = end..(end + super::MAX_TYPE).min(self.toks.len());
            let mut open = 0usize;
            for at in near {
                step(1);
                open += usize::from(p(at, '<'));
                if p(at, '>') {
                    open = open.saturating_sub(1);
                    if open == 0 {
                        end = at + 1;
                        break;
                    }
                }
            }
        }
        match self.m.get(end).copied().filter(|_| p(end, '(')) {
            Some(close) if close != NO_MATCH && close > end => close + 1,
            _ => end,
        }
    }

    /// [`Self::held_by`] for the tokens `from..end`.
    fn chain(&self, from: usize, end: usize, blocks: &[Block], deep: usize) -> Option<Holder> {
        let p = |k: usize, c: char| self.tok(k).is_some_and(|t| t.is_p(c));
        let around = blocks.last().and_then(|b| b.holds.as_ref());
        let mut found: Option<Holder> = None;
        let mut k = from;
        for n in 0..MAX_LINKS {
            step(1);
            if k >= end {
                return found;
            }
            let t = self.tok(k)?;
            let close = |k: usize| self.m.get(k).copied().filter(|&c| c != NO_MATCH && c > k);
            let next = match (t.kind == Kind::Ident, close(k)) {
                (true, _) => self.after(k),
                (false, Some(close)) => close + 1,
                // Something that is no call.
                (false, None) => return found.or_else(|| self.any_in(k, end)),
            };
            let mut link = next.min(end);
            // What a call is given as a block, `a[x]`.
            while link < end && (p(link, '{') || p(link, '[')) {
                let Some(close) = close(link) else {
                    return found.or_else(|| self.any_in(link, end));
                };
                link = close + 1;
            }
            let word = t.text.as_str();
            let own = self.toks.get(k..next).unwrap_or(&[]);
            step(own.len());
            let extension = word == "publishing"
                || word == "mavenPublishing"
                || word == "getPublishing"
                || GIVES.contains(&word) && own.iter().any(is_extension);
            if n == 0 && t.is_p('(') && deep < 4 {
                // `(x as PublishingExtension).publications`.
                let cast = own.iter().position(|t| t.is_id("as"));
                let whole = cast.map_or(next - 1, |c| k + c);
                found = self.chain(k + 1, whole, blocks, deep + 1);
                if found.is_none() && own.iter().any(is_extension) {
                    let to = Targets::Unknown;
                    let level = Level::Extension;
                    found = Some(Holder {
                        level,
                        to,
                        named: false,
                    });
                }
            } else if found.is_none() && extension {
                let to = self.front(from, k, blocks);
                let through = k > from && self.toks[from..k].iter().any(|t| t.is_id("extensions"));
                found = Some(Holder {
                    level: Level::Extension,
                    to,
                    named: word == "publishing" && !self.kotlin && !through,
                });
            } else if word == "publications" || word == "getPublications" {
                let to = match (&found, around) {
                    (Some(h), _) => h.to.clone(),
                    // `publications {` in a block for the extension, `it.publications {`.
                    (None, Some(h)) if k == from || self.is_own(from, k, blocks) => h.to.clone(),
                    _ => self.front(from, k, blocks),
                };
                let named = found.as_ref().or(around).is_some_and(|h| h.named);
                found = Some(Holder {
                    level: Level::Publications,
                    to,
                    named,
                });
            } else if n == 0 && self.containers.contains(word) {
                let to = Targets::Unknown;
                let level = Level::Publications;
                found = Some(Holder {
                    level,
                    to,
                    named: false,
                });
            } else if n == 0 && link >= end {
                // `with {`, `it.run {` in such a block.
                return around.filter(|_| PASS.contains(&word)).cloned();
            } else if n == 0 && self.is_own(k, k + 2, blocks) && around.is_some() {
                found = around.cloned();
            } else if found.is_some() && !PASS.contains(&word) && t.kind == Kind::Ident {
                // Some publications of them, or something else of the extension.
                return None;
            }
            k = link;
            while p(k, '.') || p(k, '?') || p(k, '!') {
                k += 1;
            }
        }
        // Behind so many, any.
        let found = found.map(|h| Holder {
            level: h.level,
            to: Targets::Unknown,
            named: h.named,
        });
        found.or_else(|| self.any_in(k, end))
    }

    /// What the tokens `from..end`, which are not read, can be about: publications of any
    /// project when they name some.
    fn any_in(&self, from: usize, end: usize) -> Option<Holder> {
        let all = self.toks.get(from..end)?;
        step(all.len());
        let mut words = all
            .iter()
            .rev()
            .filter(|t| t.is_id("publications") || is_extension(t) || t.is_id("publishing"));
        let level = match words.next()?.is_id("publications") {
            true => Level::Publications,
            false => Level::Extension,
        };
        Some(Holder {
            level,
            to: Targets::Unknown,
            named: false,
        })
    }

    /// Whether the tokens `from..to` are the parameter of the last block and a dot.
    fn is_own(&self, from: usize, to: usize, blocks: &[Block]) -> bool {
        let Some(b) = blocks.iter().rev().find(|b| !is_passed(b)) else {
            return false;
        };
        let Some(t) = self.tok(from).filter(|_| from + 2 == to) else {
            return false;
        };
        let (own, name) = self.parameters(b.at);
        match own {
            true => name == Some(t.text.as_str()),
            false => t.is_id("it") || t.is_id("this") && self.kotlin,
        }
    }

    /// The projects that the start `from..k` of a chain gives.
    pub(super) fn front(&self, from: usize, k: usize, blocks: &[Block]) -> Targets {
        const LINKS: &[&str] = &["convention", "extensions", "getExtensions"];
        // `p.extensions.publishing`: up to `p`.
        let mut end = k;
        for _ in 0..3 {
            let last = end
                .checked_sub(1)
                .filter(|&d| d > from && self.toks[d].is_p('.'));
            let Some(dot) = last else { break };
            end = dot;
            while end > from && (self.toks[end - 1].is_p('?') || self.toks[end - 1].is_p('!')) {
                end -= 1;
            }
            let word = match self.toks[end - 1].is_p(')') {
                true => self.m.get(end - 1).and_then(|o| o.checked_sub(1)),
                false => Some(end - 1),
            };
            match word.filter(|&w| w >= from && LINKS.iter().any(|l| self.toks[w].is_id(l))) {
                Some(w) => end = w,
                None => break,
            }
        }
        match self.toks.get(from..end).unwrap_or(&[]) {
            [] => self.targets(blocks),
            [t] if t.is_id("project") && self.bound("project", blocks).is_none() => {
                self.targets(blocks)
            }
            [t] if t.is_id("this") && self.kotlin => self.targets(blocks),
            [t] if matches!(self.bound_to(&t.text, blocks), Some(None)) => Targets::Unknown,
            e => self.projects_of(e, blocks).unwrap_or(Targets::Unknown),
        }
    }

    /// What the block at `i` is about; `blocks`: those around it.
    pub(super) fn holds_what(&self, i: usize, b: &Block, blocks: &[Block]) -> Option<Holder> {
        let around = blocks.last().and_then(|b| b.holds.as_ref());
        if is_passed(b) {
            return around.cloned();
        }
        self.held_by(self.called(i)?, blocks)
    }
}
