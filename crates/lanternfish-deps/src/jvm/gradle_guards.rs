//! What decides if a statement of a build script is run for a project.
//!
//! `if (name == "x") {` in a block for several projects is for that project
//! alone, `else` for the others, and what follows `if (name == "x") return`
//! for those too. [`Reader::come_to`] is told each token in turn, and keeps
//! what each project has to meet for the ones to come: in the block of a
//! branch, in a branch without one, and behind a statement that leaves the
//! block that is run for each project.
//!
//! Read are `if` and `else`, `when` and `switch`, and `return`, `break` and
//! `continue`, with conditions on the name and the path of a project and on
//! which project it is. A condition that asks a project for anything else may
//! leave out any of them ([`Pred::Unknown`]). One that asks no project for
//! anything is the same for all of them, and makes no difference here.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use super::gradle::{Kind, Tok, logical_end, split_commas, stmt_start};
use super::gradle_receivers::{Meaning, Names, Place, Pred, Reader, Thing};

/// Most conditions that one branch is held to, and most that a project has to
/// meet.
const MAX_CONDS: usize = 32;
const MAX_ONLY: usize = 64;

/// A condition that has to hold, or not to.
#[derive(Debug, Clone)]
pub(super) enum Cond {
    Is(Rc<Vec<Tok>>, bool),
    /// One that is not read.
    Open,
}

/// What decides if something is run.
#[derive(Debug, Clone, Default)]
pub(super) struct Guard {
    /// What the project has to meet that names without a receiver are of.
    own: Vec<Pred>,
    /// The same of projects by the names that they have.
    named: Vec<(String, Pred)>,
    /// What the project of the script itself has to meet.
    given: Vec<Pred>,
    /// Something else decides too, which is the same for each project.
    more: bool,
}

/// What holds from one token to another, and stands in no block of its own.
#[derive(Debug, Clone)]
pub(super) struct Mark {
    pub until: usize,
    pub of: Meaning,
}

/// The conditions of the branches that are come to.
#[derive(Debug, Default)]
pub(super) struct Branches {
    /// By where the block of the branch opens.
    blocks: HashMap<usize, Vec<Cond>>,
    /// By where a branch without a block starts, and where that ends.
    others: HashMap<usize, (Vec<Cond>, usize)>,
    /// By an `else`: what did not hold before it.
    before: HashMap<usize, Vec<Cond>>,
    /// The last statement whose end was looked for, and that.
    end: Option<(usize, usize)>,
}

fn is_group(t: &Tok) -> bool {
    ['(', '[', '{'].iter().any(|c| t.is_p(*c))
}

/// `pred` or something that is not known.
fn perhaps(pred: Pred) -> Pred {
    Pred::One(vec![pred, Pred::Unknown])
}

impl Reader<'_> {
    /// Read what the token at `i` decides for those to come.
    pub(super) fn come_to(&mut self, i: usize) {
        self.at.set(i);
        let marks = match self.open.last_mut() {
            Some(block) => &mut block.marks,
            None => &mut self.marks,
        };
        if marks.iter().any(|mark| mark.until <= i) {
            marks.retain(|mark| mark.until > i);
        }
        if let Some((conds, until)) = self.branches.others.remove(&i) {
            self.mark(&conds, until);
        }
        let Some(t) = self.tok(i).filter(|t| t.kind == Kind::Ident) else {
            return;
        };
        let member = i.checked_sub(1).is_some_and(|k| self.is(k, '.'));
        if member || self.is_within_rule() {
            return;
        }
        match t.text.as_str() {
            "if" => self.come_to_if(i),
            "else" => self.come_to_else(i),
            "when" if self.kotlin => self.come_to_when(i),
            "switch" if !self.kotlin => self.come_to_switch(i),
            "return" | "break" | "continue" if stmt_start(self.toks, i) || self.is_branch(i) => {
                self.leave(i);
            }
            _ => {}
        }
    }

    /// Whether the closure of a rule is around, which is read as a whole.
    fn is_within_rule(&self) -> bool {
        self.open.last().is_some_and(|b| b.rule)
    }

    /// Whether what starts at `i` is a branch without a block.
    fn is_branch(&self, i: usize) -> bool {
        let Some(last) = i.checked_sub(1) else {
            return true;
        };
        let head = self.is(last, ')') || self.tok(last).is_some_and(|t| t.is_id("else"));
        // `?: return`, `-> return`, `case "x": return`
        head || [':', '>'].iter().any(|c| self.is(last, *c))
    }

    /// Whether something in the loop whose block opens at `open` leaves it
    /// before its end.
    pub(super) fn ends_early(&self, open: usize) -> bool {
        const INNER: &[&str] = &["for", "while", "do", "switch"];
        let Some(end) = self.close(open) else {
            return true;
        };
        // How far a `break` is one of something else, and a `return` too.
        let (mut inner, mut closure) = (0, 0);
        for k in open + 1..end {
            let Some(t) = self.tok(k) else {
                break;
            };
            let member = self.is(k - 1, '.');
            let word = |all: &[&str]| t.kind == Kind::Ident && !member && all.contains(&&*t.text);
            if word(INNER) {
                let head = self.close(k + 1).filter(|_| self.is(k + 1, '('));
                let block = head.map_or(k + 1, |head| head + 1);
                inner = inner.max(self.close(block).unwrap_or(k));
            } else if t.is_p('{') && !self.is_block(k) && !self.kotlin {
                closure = closure.max(self.close(k).unwrap_or(k));
            } else if (word(&["break"]) && k > inner) || (word(&["return"]) && k > closure) {
                return true;
            }
        }
        false
    }

    /// Whether the bracket at `k` opens the block of a statement, and no
    /// closure.
    fn is_block(&self, k: usize) -> bool {
        const HEADS: &[&str] = &["if", "for", "while", "switch", "when", "catch"];
        const WORDS: &[&str] = &["else", "try", "finally", "do"];
        let Some(before) = k.checked_sub(1) else {
            return false;
        };
        let is = |k: usize, all: &[&str]| {
            (self.tok(k)).is_some_and(|t| t.kind == Kind::Ident && all.contains(&&*t.text))
        };
        if self.is(before, ')') {
            let head = self.m.get(before).and_then(|open| open.checked_sub(1));
            return head.is_some_and(|head| is(head, HEADS));
        }
        is(before, WORDS)
    }

    /// Where the one statement ends that starts at `k`.
    fn end_of(&mut self, k: usize) -> usize {
        let mut k = k;
        loop {
            if self.is(k, '{') {
                return self.close(k).map_or(self.toks.len(), |end| end + 1);
            }
            let is_if = self.tok(k).is_some_and(|t| t.is_id("if"));
            if let Some(close) = self.close(k + 1).filter(|_| is_if && self.is(k + 1, '(')) {
                let end = if self.is(close + 1, '{') {
                    self.close(close + 1).map(|end| end + 1)
                } else {
                    None
                };
                match end {
                    // `if (x) { } else ...`
                    Some(end) if self.tok(end).is_some_and(|t| t.is_id("else")) => k = end + 1,
                    Some(end) => return end,
                    None => k = close + 1,
                }
                continue;
            }
            // Statements in one another on a line end together.
            let end = match self.branches.end {
                Some((from, end)) if from <= k && k < end => end,
                _ => {
                    let end = logical_end(self.toks, self.m, k, false).max(k + 1);
                    self.branches.end = Some((k, end));
                    end
                }
            };
            let mut at = k;
            while at < end {
                if self.tok(at).is_some_and(|t| t.is_id("else")) && at > k {
                    return at;
                }
                let inner = self.tok(at).is_some_and(is_group);
                at = self.close(at).filter(|_| inner).unwrap_or(at) + 1;
            }
            return end;
        }
    }

    /// Keep the conditions `conds` for the branch at `k`, and give where that
    /// ends.
    fn branch(&mut self, k: usize, conds: Vec<Cond>) -> usize {
        let end = self.end_of(k);
        if self.is(k, '{') {
            self.branches.blocks.insert(k, conds);
        } else {
            self.branches.others.insert(k, (conds, end));
        }
        end
    }

    fn come_to_if(&mut self, i: usize) {
        let Some(close) = self.close(i + 1).filter(|_| self.is(i + 1, '(')) else {
            return;
        };
        let mut conds = i
            .checked_sub(1)
            .and_then(|k| self.branches.before.remove(&k))
            .unwrap_or_default();
        let toks = self.toks.get(i + 2..close).unwrap_or_default();
        let toks = Rc::new(toks.to_vec());
        let mut then = conds.clone();
        then.push(Cond::Is(toks.clone(), true));
        let end = self.branch(close + 1, then);
        let at = end + usize::from(self.is(end, ';'));
        if self.tok(at).is_some_and(|t| t.is_id("else")) {
            conds.push(Cond::Is(toks, false));
            if conds.len() > MAX_CONDS {
                conds = vec![Cond::Open];
            }
            self.branches.before.insert(at, conds);
        }
    }

    fn come_to_else(&mut self, i: usize) {
        // `else ->`
        if self.is(i + 1, '-') {
            return;
        }
        let is_if = self.tok(i + 1).is_some_and(|t| t.is_id("if"));
        if is_if {
            self.branches
                .before
                .entry(i)
                .or_insert_with(|| vec![Cond::Open]);
            return;
        }
        let conds = self.branches.before.remove(&i);
        self.branch(i + 1, conds.unwrap_or_else(|| vec![Cond::Open]));
    }

    /// `when (name) { "a", "b" -> x; else -> y }`
    fn come_to_when(&mut self, i: usize) {
        let mut open = i + 1;
        let mut on: Option<Vec<Tok>> = None;
        if let Some(close) = self.close(open).filter(|_| self.is(open, '(')) {
            on = self.toks.get(open + 1..close).map(<[Tok]>::to_vec);
            open = close + 1;
        }
        let Some(close) = self.close(open).filter(|_| self.is(open, '{')) else {
            return;
        };
        let mut before: Vec<Cond> = Vec::new();
        let mut k = open + 1;
        while k < close {
            let arrow = |k: usize| self.is(k, '-') && self.is(k + 1, '>');
            let mut at = k;
            while at < close && !arrow(at) {
                let inner = self.tok(at).is_some_and(is_group);
                at = self.close(at).filter(|_| inner).unwrap_or(at) + 1;
            }
            if at >= close {
                return;
            }
            let asked = self.toks.get(k..at).unwrap_or_default();
            let asked: Vec<Tok> = asked.iter().filter(|t| !t.is_p(';')).cloned().collect();
            let mut conds = before.clone();
            if !matches!(&asked[..], [one] if one.is_id("else")) {
                let one = Rc::new(one_of(on.as_deref(), &asked));
                conds.push(Cond::Is(one.clone(), true));
                before.push(Cond::Is(one, false));
                if before.len() > MAX_CONDS {
                    before = vec![Cond::Open];
                }
            }
            k = self.branch(at + 2, conds).max(at + 2);
        }
    }

    /// `switch (name) { case "a": x; break; default: y }`
    fn come_to_switch(&mut self, i: usize) {
        let head = self.close(i + 1).filter(|_| self.is(i + 1, '('));
        let Some(head) = head.filter(|head| self.is(head + 1, '{')) else {
            return;
        };
        let Some(close) = self.close(head + 1) else {
            return;
        };
        let on = self.toks.get(i + 2..head).unwrap_or_default().to_vec();
        // Where each of them starts, and what it asks for: `None` is the rest.
        let mut cases: Vec<(usize, usize, Option<Vec<Tok>>)> = Vec::new();
        // Whether each of them surely leaves, and whether it can.
        let mut leaves: Vec<(bool, bool)> = Vec::new();
        let mut k = head + 2;
        while k < close {
            let first = stmt_start(self.toks, k) || self.is(k - 1, ':');
            let word = |word: &str| self.tok(k).is_some_and(|t| t.is_id(word)) && first;
            if word("case") || (word("default") && self.is(k + 1, ':')) {
                let mut at = k + 1;
                while at < close && !self.is(at, ':') {
                    let inner = self.tok(at).is_some_and(is_group);
                    at = self.close(at).filter(|_| inner).unwrap_or(at) + 1;
                }
                let asked = self.toks.get(k + 1..at).unwrap_or_default();
                let asked = word("case").then(|| one_of(Some(&on), asked));
                if let Some(last) = cases.last_mut() {
                    last.1 = k;
                }
                cases.push((at + 1, close, asked));
                leaves.push((false, false));
                k = at + 1;
                continue;
            }
            let ends = ["break", "return", "continue", "throw"];
            let inner = self.tok(k).is_some_and(is_group);
            let next = self.close(k).filter(|_| inner).unwrap_or(k) + 1;
            let within = self.toks.get(k..next).unwrap_or_default();
            if let Some(last) = leaves.last_mut() {
                last.0 |= ends.iter().any(|end| word(end));
                last.1 |= within.iter().any(|t| ends.iter().any(|end| t.is_id(end)));
            }
            k = next;
        }
        let like = |text: &str, kind: Kind| Tok {
            kind,
            text: text.to_string(),
            line: self.tok(i).map_or(0, |t| t.line),
            interp: false,
        };
        let or = [like("|", Kind::Punct), like("|", Kind::Punct)];
        let brackets = |of: &[Tok]| {
            let mut out = vec![like("(", Kind::Punct)];
            out.extend_from_slice(of);
            out.push(like(")", Kind::Punct));
            out
        };
        let too_many = cases.len() > MAX_CONDS;
        // What none of the others asks for.
        let mut rest = vec![like("!", Kind::Punct)];
        let all: Vec<&Vec<Tok>> = cases.iter().filter_map(|(_, _, of)| of.as_ref()).collect();
        rest.extend(brackets(
            &all.into_iter().cloned().collect::<Vec<_>>().join(&or[..]),
        ));
        // Without a `break` it goes on with the next one.
        let mut fall: Vec<Vec<Tok>> = Vec::new();
        let mut found = Vec::new();
        // The first one that has it is the one that counts.
        let mut before: Vec<Vec<Tok>> = Vec::new();
        let mut texts: HashSet<String> = HashSet::new();
        let mut open = false;
        for ((from, to, asked), leaves) in cases.into_iter().zip(leaves) {
            let asked = asked.map(|asked| {
                // Behind the value that is asked for: `== "x"`, `in ["x", "y"]`.
                let of = asked.get(on.len() + 1..).unwrap_or_default();
                let plain = |t: &Tok| t.kind == Kind::Str && !(t.interp && t.text.contains('$'));
                let known = (of.iter()).all(|t| plain(t) || t.kind == Kind::Punct || t.is_id("in"));
                let own = of.iter().filter(|t| t.kind == Kind::Str);
                let own: Vec<String> = own.map(|t| t.text.clone()).collect();
                // One that is not read can be the same as each behind it.
                open |= !known;
                let again = open || own.iter().any(|text| texts.contains(text));
                texts.extend(own);
                let mut out = asked.clone();
                if !before.is_empty() && again && !too_many {
                    out = brackets(&asked);
                    out.extend([like("&", Kind::Punct), like("&", Kind::Punct)]);
                    out.push(like("!", Kind::Punct));
                    out.extend(brackets(&before.join(&or[..])));
                }
                before.push(asked);
                out
            });
            fall.push(asked.unwrap_or_else(|| rest.clone()));
            let cond = if too_many {
                Cond::Open
            } else {
                Cond::Is(Rc::new(fall.join(&or[..])), true)
            };
            if from < to {
                found.push((from, vec![cond], to));
            }
            if leaves.0 {
                fall.clear();
            } else if leaves.1 {
                // `if (x) break`: it can go on or not.
                let mut perhaps = brackets(&fall.join(&or[..]));
                perhaps.extend([like("&", Kind::Punct), like("&", Kind::Punct)]);
                let mut asks = on.clone();
                asks.extend([like("=", Kind::Punct), like("~", Kind::Punct)]);
                asks.push(like("x", Kind::Ident));
                perhaps.extend(brackets(&asks));
                fall = vec![brackets(&perhaps)];
            }
        }
        for (from, conds, to) in found {
            self.branches.others.insert(from, (conds, to));
        }
    }

    // ---------------------------------------------------------- guards

    /// What the block that opens at `open` is run for, where a condition
    /// decides on it.
    pub(super) fn guard_at(&mut self, open: usize) -> Option<Guard> {
        let conds = self.branches.blocks.remove(&open)?;
        Some(self.guard(&conds))
    }

    fn guard(&self, conds: &[Cond]) -> Guard {
        let mut out = Guard::default();
        let own = self.own_project();
        for cond in conds {
            let Cond::Is(toks, holds) = cond else {
                // It may ask for anything.
                if own
                    .as_ref()
                    .is_some_and(|(_, place)| place.spread.is_some())
                {
                    out.own.push(Pred::Unknown);
                }
                for name in self.names_of_projects() {
                    out.named.push((name, Pred::Unknown));
                }
                out.more = true;
                continue;
            };
            let place = own.as_ref().map(|(_, place)| place);
            if toks.iter().any(|t| t.is_id("findProject")) {
                out.given.push(Pred::IfThere);
            }
            let toks = &self.with_values(toks);
            if let Some((place, name, pred)) = self.asked(toks, place) {
                let pred = if *holds {
                    pred
                } else {
                    Pred::Not(Rc::new(pred))
                };
                match name.filter(|name| !self.is_own_name(name)) {
                    _ if place.spread.is_none() => out.given.push(pred),
                    None => out.own.push(pred),
                    Some(name) => out.named.push((name, pred)),
                }
                continue;
            }
            let asks = self.asks_of(toks, place);
            // `name.let { if (it == "x") return }`
            if self.has_of_a_name(toks) && place.is_some_and(|place| place.spread.is_some()) {
                out.own.push(Pred::Unknown);
            }
            out.more |= asks.iter().all(|(_, place)| place.spread.is_none());
            for (name, place) in asks {
                if place.spread.is_none() {
                    continue;
                }
                match name.filter(|name| !self.is_own_name(name)) {
                    None => out.own.push(Pred::Unknown),
                    Some(name) => out.named.push((name, Pred::Unknown)),
                }
            }
        }
        out
    }

    /// Whether `toks` has the parameter of a closure or a loop that is called
    /// on the name of a project, or on something else that goes by it.
    fn has_of_a_name(&self, toks: &[Tok]) -> bool {
        const NAMES: &[&str] = &["name", "path", "displayName", "projectDir"];
        let own = self.own_project().map(|(_, place)| place);
        toks.iter().enumerate().any(|(k, t)| {
            let member = k > 0 && toks.get(k - 1).is_some_and(|t| t.is_p('.'));
            if t.kind != Kind::Ident || member {
                return false;
            }
            let has = |b: &&Meaning| {
                b.named.iter().any(|(name, _)| *name == t.text)
                    || (t.is_id("it") && b.closure && b.named.is_empty())
            };
            let Some(block) = self.open.iter().rev().find(has) else {
                return false;
            };
            let of = block.named.iter().find(|(name, _)| *name == t.text);
            if matches!(
                of.map(|(_, thing)| thing).or(block.it.as_ref()),
                Some(Thing::Project(_))
            ) {
                return false;
            }
            let head = self.toks.get(self.start_of(block.open)..block.open);
            let head = head.unwrap_or_default();
            head.iter().any(|t| NAMES.iter().any(|name| t.is_id(name)))
                && !self.asks_of(head, own.as_ref()).is_empty()
        })
    }

    /// Where the statement starts that the token at `i` is in.
    fn start_of(&self, i: usize) -> usize {
        let mut at = i;
        for _ in 0..MAX_ONLY {
            let Some(before) = at.checked_sub(1) else {
                break;
            };
            // From the end of a group to where it opens.
            let open = self.m.get(before).copied().filter(|open| *open < before);
            let next = open.unwrap_or(before);
            if open.is_none() && self.tok(next).is_some_and(is_group) {
                break;
            }
            at = next;
            if stmt_start(self.toks, at) {
                break;
            }
        }
        at
    }

    /// `toks` with the variables of the block that is run for each project as
    /// their values: `def isBom = name.endsWith("-bom")`. One that has several
    /// is as good as `name =~ x`.
    fn with_values(&self, toks: &Rc<Vec<Tok>>) -> Rc<Vec<Tok>> {
        let block = self.meanings().find(|b| b.closure);
        let from = block.map_or(0, |b| b.open);
        let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
        let own = |k: usize, t: &Tok| {
            let member = k.checked_sub(1).is_some_and(|k| is(k, '.'));
            t.kind == Kind::Ident && !member && !is(k + 1, '(')
        };
        let mut out: Vec<Tok> = Vec::new();
        let mut found = false;
        for (k, t) in toks.iter().enumerate() {
            let declared = Some(t).filter(|t| own(k, t));
            let at = declared.and_then(|t| self.declared_after(&t.text, from));
            if at.is_none() {
                out.push(t.clone());
                continue;
            }
            found = true;
            let sign = |c: &str| Tok {
                kind: Kind::Punct,
                text: c.to_string(),
                line: t.line,
                interp: false,
            };
            let value = self
                .one_value(&t.text)
                .and_then(|(a, b)| self.toks.get(a..b));
            match value.filter(|value| value.len() <= MAX_ONLY) {
                Some(value) => {
                    let chain = |t: &Tok| matches!(t.kind, Kind::Ident | Kind::Str) || t.is_p('.');
                    let alone = value.iter().all(chain);
                    out.extend((!alone).then(|| sign("(")));
                    out.extend_from_slice(value);
                    out.extend((!alone).then(|| sign(")")));
                }
                None => {
                    let name = |text: &str| Tok {
                        kind: Kind::Ident,
                        ..sign(text)
                    };
                    out.extend([sign("("), name("name"), sign("=")]);
                    out.extend([sign("~"), name("x"), sign(")")]);
                }
            }
        }
        if found { Rc::new(out) } else { toks.clone() }
    }

    /// The names that stand for projects here.
    fn names_of_projects(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for of in self.meanings() {
            let of_it = of.it.as_ref().map(|it| ("it", it));
            let named = of.named.iter().map(|(name, thing)| (name.as_str(), thing));
            for (name, thing) in named.chain(of_it) {
                let is = matches!(thing, Thing::Project(place) if place.spread.is_some());
                if is && !out.iter().any(|known| known == name) {
                    out.push(name.to_string());
                }
            }
        }
        out
    }

    /// The project that names without a receiver are of, or whose dependencies
    /// they are of. `None`: they are of something else.
    pub(super) fn own_project(&self) -> Option<(Thing, Place)> {
        for of in self.meanings() {
            match &of.names {
                Names::Around => {}
                Names::Of(thing) => {
                    return match thing {
                        Thing::Project(place)
                        | Thing::Dependencies(place)
                        | Thing::Constraints(place) => Some((thing.clone(), place.clone())),
                        _ => None,
                    };
                }
            }
        }
        Some((Thing::Project(Place::own()), Place::own()))
    }

    /// Whether `name` is the same project as the one that names without a
    /// receiver are of: `subprojects { p ->`, `p.dependencies {`.
    fn is_own_name(&self, name: &str) -> bool {
        for of in self.meanings() {
            let has = of.named.iter().any(|(n, _)| n == name) || (name == "it" && of.it.is_some());
            match &of.names {
                Names::Of(Thing::Project(_)) if has => return true,
                Names::Of(Thing::Dependencies(_) | Thing::Constraints(_)) if of.closure => {
                    if let Some(on) = &of.on {
                        return on == name;
                    }
                }
                Names::Of(_) if of.closure || has => return false,
                // `afterEvaluate {` has the project around it.
                Names::Around if has && of.closure => {
                    let same = ["afterEvaluate", "beforeEvaluate"].contains(&of.name.as_str());
                    return same && of.on.is_none() && self.own_project().is_some();
                }
                _ if has => return false,
                _ => {}
            }
        }
        false
    }

    /// Give `out` what `guard` leaves of the projects around it.
    pub(super) fn narrow(&self, guard: &Guard, out: &mut Meaning) {
        if !guard.own.is_empty()
            && let Some((thing, place)) = self.own_project()
            && place.spread.is_some()
        {
            let narrowed = less(&place, &guard.own);
            for name in self.names_of_projects() {
                if self.is_own_name(&name) {
                    out.named.push((name, Thing::Project(narrowed.clone())));
                }
            }
            out.names = Names::Of(match thing {
                Thing::Dependencies(_) => Thing::Dependencies(narrowed),
                Thing::Constraints(_) => Thing::Constraints(narrowed),
                _ => Thing::Project(narrowed),
            });
        }
        for (name, pred) in &guard.named {
            let known = out.named.iter().position(|(n, _)| n == name);
            let place = match known.and_then(|k| out.named.get(k)) {
                Some((_, Thing::Project(place))) => Some(place.clone()),
                _ => self.project_named(name),
            };
            let Some(place) = place else {
                continue;
            };
            let one = Thing::Project(less(&place, std::slice::from_ref(pred)));
            match known.and_then(|k| out.named.get_mut(k)) {
                Some(old) => old.1 = one,
                None => out.named.push((name.clone(), one)),
            }
        }
        if !guard.given.is_empty() {
            let mut all = guard.given.clone();
            all.extend(out.given.take());
            out.given = Some(Pred::All(Rc::new(all)));
        }
        out.guard = Some(guard.clone());
    }

    /// Keep what holds from here until the token `until`.
    fn mark(&mut self, conds: &[Cond], until: usize) {
        let guard = self.guard(conds);
        let mut of = Meaning::mark(self.at.get());
        self.narrow(&guard, &mut of);
        self.push_mark(Mark { until, of }, self.open.len());
    }

    /// The marks of the block `level`, counted from 1; 0 is the script.
    fn marks_of(&mut self, level: usize) -> &mut Vec<Mark> {
        match level.checked_sub(1).and_then(|k| self.open.get_mut(k)) {
            Some(block) => &mut block.marks,
            None => &mut self.marks,
        }
    }

    /// Give what `of` has already what `rest` leaves of it too.
    fn tighten(&self, rest: &Guard, of: &mut Meaning) {
        if let Names::Of(
            Thing::Project(place) | Thing::Dependencies(place) | Thing::Constraints(place),
        ) = &mut of.names
        {
            *place = less(place, &rest.own);
        }
        for (name, thing) in &mut of.named {
            let Thing::Project(place) = thing else {
                continue;
            };
            if self.is_own_name(name) {
                *place = less(place, &rest.own);
            }
            for (_, pred) in rest.named.iter().filter(|(n, _)| n == name) {
                *place = less(place, std::slice::from_ref(pred));
            }
        }
        if !rest.given.is_empty() {
            let mut all = rest.given.clone();
            all.extend(of.given.take());
            of.given = Some(Pred::All(Rc::new(all)));
        }
    }

    /// Put a mark in the block `level`, counted from 1; 0 is the script.
    fn push_mark(&mut self, mark: Mark, level: usize) {
        let at = self.at.get();
        let marks = self.marks_of(level);
        // One that holds up to the end of the block takes the place of the last
        // one that does, of which it has all that names mean.
        let last = marks.iter().rposition(|mark| mark.until > at);
        let last = last
            .and_then(|k| marks.get_mut(k))
            .map(|last| (last.until, &mut last.of));
        let Some((usize::MAX, old)) = last.filter(|_| mark.until == usize::MAX) else {
            marks.push(mark);
            return;
        };
        let new = mark.of;
        if !matches!(new.names, Names::Around) {
            old.names = new.names;
        }
        for (name, thing) in new.named {
            match old.named.iter_mut().find(|(known, _)| *known == name) {
                Some(known) => known.1 = thing,
                None => old.named.push((name, thing)),
            }
        }
        old.given = match (old.given.take(), new.given) {
            (Some(a), Some(b)) => {
                let mut all = match a {
                    Pred::All(all) => Rc::unwrap_or_clone(all),
                    a => vec![a],
                };
                match all.len() {
                    0..MAX_ONLY => all.push(b),
                    MAX_ONLY => all.push(Pred::Unknown),
                    _ => {}
                }
                Some(Pred::All(Rc::new(all)))
            }
            (a, b) => a.or(b),
        };
    }

    /// What follows a `return`, a `break` or a `continue` is not run where that
    /// is.
    fn leave(&mut self, i: usize) {
        let word = self.tok(i).map_or("", |t| t.text.as_str());
        let label = self
            .is(i + 1, '@')
            .then(|| self.tok(i + 2).map_or("", |t| t.text.as_str()));
        const LOOPS: &[&str] = &["for", "while", "do"];
        let is_left = |b: &Meaning| match (word, label) {
            ("return", Some(label)) => (b.closure && b.name == label) || b.function,
            ("return", None) => b.function || (b.closure && !self.kotlin),
            (_, None) if word == "break" && b.name == "switch" => true,
            _ => LOOPS.contains(&b.name.as_str()),
        };
        // The blocks that it leaves, the outermost of them first.
        let level = self.open.iter().rposition(is_left).map_or(0, |k| k + 1);
        let mut guards: Vec<Guard> = Vec::new();
        let mut more = false;
        let outer = level.checked_sub(1).and_then(|k| self.open.get(k));
        let marks = outer.map_or(&self.marks, |b| &b.marks);
        let of_marks = |marks: &[Mark]| -> Vec<Guard> {
            let here = marks.iter().filter(|m| m.until > i);
            here.filter_map(|m| m.of.guard.clone()).collect()
        };
        guards.extend(of_marks(marks));
        for block in self.open.get(level..).unwrap_or_default() {
            match &block.guard {
                Some(guard) => guards.push(guard.clone()),
                // A loop or a closure, which can be run or not.
                None => more = true,
            }
            guards.extend(of_marks(&block.marks));
        }
        if outer.is_some_and(|b| b.name == "switch" && word == "break") {
            // It ends the case, and what it falls through to. The conditions of
            // the case itself are the first ones.
            let until = marks.iter().map(|m| m.until);
            let until = until.filter(|u| *u > i && *u != usize::MAX).max();
            let asks = guards
                .iter()
                .skip(1)
                .any(|g| !g.own.is_empty() || !g.named.is_empty() || !g.given.is_empty());
            if let Some(until) = until.filter(|_| asks) {
                // For all that is left of the case, and not for the branch that
                // leaves it.
                let end = self.end_of(i);
                self.at.set(end);
                // And in the blocks within it up to their ends.
                for one in level..=self.open.len() {
                    self.upto.set(Some(one));
                    let guard = self.guard(&[Cond::Open]);
                    let mut of = Meaning::mark(end);
                    self.narrow(&guard, &mut of);
                    self.upto.set(None);
                    let until = if one == level { until } else { usize::MAX };
                    self.push_mark(Mark { until, of }, one);
                }
                self.at.set(i);
            }
            return;
        }
        let always = guards.is_empty() && !more;
        let mut left = Guard {
            more,
            ..Guard::default()
        };
        for guard in guards {
            left.own.extend(guard.own);
            left.named.extend(guard.named);
            let given = guard.given.into_iter();
            left.given
                .extend(given.filter(|pred| *pred != Pred::IfThere));
            left.more |= guard.more;
        }
        // `val x = name.y ?: return`
        let elvis = (i.checked_sub(2)).filter(|k| self.is(*k, '?') && self.is(k + 1, ':'));
        if let Some(elvis) = elvis {
            let of = self
                .toks
                .get(self.start_of(elvis)..elvis)
                .unwrap_or_default();
            let guard = self.guard(&[Cond::Is(Rc::new(of.to_vec()), true)]);
            let unread = |all: &[Pred]| all.iter().map(|_| Pred::Unknown).collect::<Vec<_>>();
            left.own.extend(unread(&guard.own));
            left.given.extend(unread(&guard.given));
            let named = guard
                .named
                .into_iter()
                .map(|(name, _)| (name, Pred::Unknown));
            left.named.extend(named);
        } else if always {
            // Nothing that follows is run at all.
            match self.own_project() {
                Some((_, place)) if place.spread.is_some() => left.own.push(Pred::Unknown),
                Some(_) => left.given.push(Pred::Unknown),
                None => {}
            }
        }
        // Behind a `break` it goes by the order of the projects too.
        let not = |all: Vec<Pred>, more: bool| {
            if all.len() > MAX_CONDS {
                return Pred::Unknown;
            }
            let not = Pred::Not(Rc::new(Pred::All(Rc::new(all))));
            if word == "break" {
                Pred::Unknown
            } else if more {
                perhaps(not)
            } else {
                not
            }
        };
        let mut rest = Guard::default();
        let sides = [!left.own.is_empty(), !left.given.is_empty()];
        let mut names: Vec<String> = left.named.iter().map(|(name, _)| name.clone()).collect();
        names.sort_unstable();
        names.dedup();
        // One that goes by two projects is not told apart.
        let more = left.more || sides.iter().filter(|s| **s).count() + names.len() > 1;
        if sides[0] {
            rest.own.push(not(left.own, more));
        }
        if sides[1] {
            rest.given.push(not(left.given, more));
        }
        for name in names {
            let of = left.named.iter().filter(|(n, _)| *n == name);
            let of = of.map(|(_, pred)| pred.clone()).collect();
            rest.named.push((name, not(of, more)));
        }
        if rest.own.is_empty() && rest.named.is_empty() && rest.given.is_empty() {
            return;
        }
        // Those that are in one another have what is left each for itself. The
        // branch that leaves them ends here.
        let end = self.end_of(i);
        self.at.set(end);
        let all = self.open.len();
        for level in level..=all {
            // What holds up to the end of the block, and what does for less:
            // the rest of a `case`.
            let marks = std::mem::take(self.marks_of(level));
            let marks = marks.into_iter().filter(|mark| mark.until > end);
            let (whole, mut parts): (Vec<Mark>, Vec<Mark>) =
                marks.partition(|mark| mark.until == usize::MAX);
            *self.marks_of(level) = whole;
            let mut of = Meaning::mark(i);
            self.upto.set(Some(level));
            self.narrow(&rest, &mut of);
            for part in &mut parts {
                self.tighten(&rest, &mut part.of);
            }
            self.upto.set(None);
            // It is no condition of what follows.
            of.guard = None;
            let until = usize::MAX;
            self.push_mark(Mark { until, of }, level);
            self.marks_of(level).extend(parts);
        }
        self.at.set(i);
    }
}

/// `place` with only those that meet `preds` too.
fn less(place: &Place, preds: &[Pred]) -> Place {
    let mut place = place.clone();
    if let Some(spread) = &mut place.spread {
        if spread.only.len() + preds.len() > MAX_ONLY {
            spread.partly = true;
        } else {
            spread.only.extend(preds.iter().cloned().map(Rc::new));
        }
    }
    place
}

/// The condition of a branch: whether `on` is one of what `asked` has, with
/// commas between them. Without `on` each of them is a condition itself.
fn one_of(on: Option<&[Tok]>, asked: &[Tok]) -> Vec<Tok> {
    let line = asked.first().map_or(0, |t| t.line);
    let sign = |c: &str| Tok {
        kind: Kind::Punct,
        text: c.to_string(),
        line,
        interp: false,
    };
    let within = |text: &str| Tok {
        kind: Kind::Ident,
        ..sign(text)
    };
    let mut out: Vec<Tok> = Vec::new();
    for one in split_commas(asked) {
        if !out.is_empty() {
            out.extend([sign("|"), sign("|")]);
        }
        let Some(on) = on else {
            out.push(sign("("));
            out.extend(one);
            out.push(sign(")"));
            continue;
        };
        out.push(sign("("));
        out.extend_from_slice(on);
        match &one[..] {
            [word, ..] if word.is_id("in") => out.extend(one),
            [bang, word, ..] if bang.is_p('!') && word.is_id("in") => out.extend(one),
            // `case ["a", "b"]:`
            [open, ..] if open.is_p('[') => {
                out.push(within("in"));
                out.extend(one);
            }
            _ => {
                out.extend([sign("="), sign("=")]);
                out.extend(one);
            }
        }
        out.push(sign(")"));
    }
    out
}
