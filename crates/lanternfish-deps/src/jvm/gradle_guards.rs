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
use super::gradle_receivers::{
    EACH, Meaning, Names, Over, Place, Pred, Reader, Spread, Text, Thing, place_of, with_templates,
};
use super::gradle_tree::{Dot, Expr, Op, Piece, Stmt, parsed};

/// Most conditions that one branch is held to, and most that a project has to
/// meet.
const MAX_CONDS: usize = 32;
const MAX_ONLY: usize = 64;

/// Most that hold in one block at a time, each up to a token of its own.
const MAX_MARKS: usize = 96;

/// Most texts of a loop that a condition is looked at for.
const MAX_TEXTS: usize = 256;

/// The longest value of a variable that is filled in, how often one goes into
/// another, and how long a condition gets by them.
const MAX_VALUE: usize = 256;
const MAX_VALUES: usize = 4;
const MAX_LONG: usize = 1024;

/// A condition that has to hold, or not to.
#[derive(Debug, Clone)]
pub(super) enum Cond {
    Is(Rc<Vec<Tok>>, bool),
    /// This decides, and how is not read.
    Either(Rc<Vec<Tok>>),
    /// One that is not read.
    Open,
}

/// What decides if something is run.
#[derive(Debug, Clone, Default)]
pub(super) struct Guard {
    /// What the element of a loop has to meet, by where the block of that
    /// opens: a project, or a text. A closure that is run for some projects is
    /// one too.
    of: Vec<(usize, Pred)>,
    /// What the project of the script itself has to meet.
    given: Vec<Pred>,
    /// Something else decides too, which is the same for each of them.
    more: bool,
}

impl Guard {
    /// One that may leave out elements of the loop at `turn`, as `pred` says.
    pub(super) fn open(turn: usize, pred: Pred) -> Guard {
        Guard {
            of: vec![(turn, pred)],
            given: Vec::new(),
            more: true,
        }
    }
}

/// What holds from one token to another, and stands in no block of its own.
#[derive(Debug, Clone)]
pub(super) struct Mark {
    from: usize,
    until: usize,
    guard: Guard,
    /// It is what a statement before it leaves.
    rest: bool,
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
    /// Where the statements end whose ends were looked for, by where they start.
    ends: HashMap<usize, usize>,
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
        self.decides = true;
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
            // The body is run where it holds, once at the least.
            "while" => {
                let close = self.close(i + 1).filter(|_| self.is(i + 1, '('));
                if let Some(close) = close.filter(|close| self.is(close + 1, '{')) {
                    let of = self.toks.get(i + 2..close).unwrap_or_default().to_vec();
                    self.branch(close + 1, vec![Cond::Is(Rc::new(of), true)]);
                }
            }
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
        // Those of `if (a) if (b) ...` end together, and are gone through once.
        let mut heads = Vec::new();
        let end = self.end_behind(k, &mut heads);
        self.branches
            .ends
            .extend(heads.into_iter().map(|k| (k, end)));
        end
    }

    fn end_behind(&self, k: usize, heads: &mut Vec<usize>) -> usize {
        let mut k = k;
        loop {
            if let Some(end) = self.branches.ends.get(&k) {
                return *end;
            }
            heads.push(k);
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
            let end = logical_end(self.toks, self.m, k, false).max(k + 1);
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
        if cases.len() > MAX_CONDS {
            // What each of them is for is not worked out.
            self.cap(i);
            let cases = cases.into_iter().filter(|(from, to, _)| from < to);
            let open = cases.map(|(from, to, _)| (from, (vec![Cond::Open], to)));
            self.branches.others.extend(open);
            return;
        }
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
                // `~/a.*/` is a pattern, and not a text.
                let sign = |t: &Tok| t.kind == Kind::Punct && !t.is_p('~');
                let known = (of.iter()).all(|t| plain(t) || sign(t) || t.is_id("in"));
                let own = of.iter().filter(|t| t.kind == Kind::Str);
                let own: Vec<String> = own.map(|t| t.text.clone()).collect();
                // One that is not read can be the same as each behind it.
                open |= !known;
                let again = open || own.iter().any(|text| texts.contains(text));
                texts.extend(own);
                let mut out = asked.clone();
                if !before.is_empty() && again {
                    out = brackets(&asked);
                    out.extend([like("&", Kind::Punct), like("&", Kind::Punct)]);
                    out.push(like("!", Kind::Punct));
                    out.extend(brackets(&before.join(&or[..])));
                }
                before.push(asked);
                out
            });
            fall.push(asked.unwrap_or_else(|| rest.clone()));
            let cond = Cond::Is(Rc::new(fall.join(&or[..])), true);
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
        if let Some(conds) = self.branches.blocks.remove(&open) {
            return Some(self.guard(&conds));
        }
        self.head(open).map(|cond| self.guard(&[cond]))
    }

    /// What decides on the call at `i` in its own statement:
    /// `name != "x" && dependencies { ... }`, `x ? a() : b()`.
    fn head(&self, i: usize) -> Option<Cond> {
        let operator = |k: usize| {
            let twice = |c: char| self.is(k, c) && self.is(k + 1, c);
            let asks = self.is(k, '?') && !self.is(k + 1, '.') && !self.kotlin;
            twice('&') || twice('|') || asks || (self.is(k, '?') && self.is(k + 1, ':'))
        };
        if stmt_start(self.toks, i) {
            return None;
        }
        let from = self.start_of(i);
        let mut found = None;
        let mut k = from;
        while k < i {
            if operator(k) {
                found = Some(k);
                break;
            }
            k = self.close(k).filter(|end| *end < i).unwrap_or(k) + 1;
        }
        let at = found?;
        // `return x && y`, `def a = x && y`
        let assigns = |k: &usize| self.is(*k, '=') && !self.is(k + 1, '=') && !self.is(k + 1, '~');
        let compares = |k: usize| {
            let before = k.checked_sub(1);
            before.is_some_and(|b| ['=', '!', '<', '>'].iter().any(|c| self.is(b, *c)))
        };
        let own = (from..at).rev().find(|k| assigns(k) && !compares(*k));
        let from = own.map_or(from, |k| k + 1);
        // All of `a && b && c()` have to hold; other operators behind the first
        // one are not told apart.
        let mut last = at;
        let mut more = false;
        let asks = self.is(at, '?') && !self.is(at + 1, ':');
        let ands = self.is(at, '&');
        let mut holds = ands || asks;
        let mut k = at + 2 - usize::from(asks);
        while k < i {
            if operator(k) {
                if ands && self.is(k, '&') {
                    last = k;
                    k += 1;
                } else {
                    more = true;
                }
            }
            // `x ? a : b`
            if asks && self.is(k, ':') {
                holds = false;
            }
            k = self.close(k).filter(|end| *end < i).unwrap_or(k) + 1;
        }
        Some(match more {
            true => Cond::Either(Rc::new(self.toks.get(from..i)?.to_vec())),
            false => Cond::Is(Rc::new(self.toks.get(from..last)?.to_vec()), holds),
        })
    }

    /// The loops and the closures around that are run for each of some, by
    /// where they open.
    fn turns(&self) -> Vec<usize> {
        let turns = self.open.iter().filter(|b| b.turn);
        turns.map(|b| b.open).collect()
    }

    fn guard(&self, conds: &[Cond]) -> Guard {
        let mut out = Guard::default();
        for cond in conds {
            let (toks, holds) = match cond {
                Cond::Is(toks, holds) => (toks, Some(*holds)),
                Cond::Either(toks) => (toks, None),
                // It may ask for anything.
                Cond::Open => {
                    let turns = self.turns().into_iter();
                    out.of.extend(turns.map(|turn| (turn, Pred::Unknown)));
                    out.more = true;
                    continue;
                }
            };
            let toks = &self.with_values(toks);
            let looks = |toks: &[Tok]| toks.iter().any(|t| t.is_id("findProject"));
            // `def p = findProject(":x")`, `if (p)`
            let is_found = |name: &String| {
                let value = self.one_value(name).and_then(|(a, b)| self.toks.get(a..b));
                value.is_some_and(looks)
            };
            if holds.is_some()
                && (looks(toks)
                    || self.names_in(toks).iter().any(is_found)
                    || self.asked_if_there(toks).is_some())
            {
                // `if (p == null)`: what comes then is run without it.
                let there = self.asked_if_there(toks);
                out.given
                    .push(match there.is_some_and(|there| Some(there) != holds) {
                        true => Pred::Not(Rc::new(Pred::IfThere)),
                        false => Pred::IfThere,
                    });
                if there.is_some() {
                    continue;
                }
            }
            let is = |pred: Pred| match holds {
                Some(true) => pred,
                Some(false) => Pred::Not(Rc::new(pred)),
                None => Pred::Unknown,
            };
            let toks = self.of_one_there(toks);
            let (own, sure) = self.own_project();
            let before = (out.of.len(), out.given.len());
            // The texts that a loop goes over.
            for (turn, pred) in self.asked_of_texts(toks) {
                out.of.push((turn, is(pred)));
            }
            let mut asked: Vec<usize> = out.of[before.0..].iter().map(|(turn, _)| *turn).collect();
            if let Some((place, pred)) = self.asked(toks, sure.then_some(&own)) {
                match &place.spread {
                    // It is asked for nothing that tells it from others.
                    None if !names_one(&pred) => match sure && self.asks_the_name(toks) {
                        true => out.given.push(Pred::Unknown),
                        false => out.more = true,
                    },
                    None => out.given.push(is(pred)),
                    Some(Spread {
                        turn: Some(turn),
                        by,
                        over,
                        from,
                        ..
                    }) => {
                        let pred = is(pred);
                        // `p.with { if (name == "x")`: of `p` too.
                        if let (Some((outer, texts)), Over::Only(paths), []) = (by, over, &from[..])
                        {
                            asked.push(*outer);
                            out.of.push((*outer, of_paths(&pred, paths, texts)));
                        }
                        asked.push(*turn);
                        out.of.push((*turn, pred));
                    }
                    // `def p = project(":$n")`: which one it is goes by the text.
                    Some(Spread {
                        by: Some((turn, texts)),
                        over,
                        from,
                        ..
                    }) => {
                        asked.push(*turn);
                        let paths = match over {
                            Over::Only(paths) if from.is_empty() => &paths[..],
                            _ => &[],
                        };
                        out.of.push((*turn, of_paths(&is(pred), paths, texts)));
                    }
                    // One that is the same each time.
                    Some(spread) => {
                        let mut spread = spread.clone();
                        spread.only.push(Rc::new(is(pred)));
                        out.given.push(Pred::Any(Rc::new(spread)));
                    }
                }
            } else {
                for place in self.asks_of(toks, Some(&own)) {
                    let Some(spread) = &place.spread else {
                        // It asks its own project for its name alone, in a way that
                        // is not read, or for something else.
                        match sure && self.asks_the_name(toks) {
                            true => out.given.push(Pred::Unknown),
                            false => out.more = true,
                        }
                        continue;
                    };
                    let turns = goes_by(spread);
                    match () {
                        () if !turns.is_empty() => {
                            asked.extend(&turns);
                            let by = spread.by.as_ref();
                            let open = |turn: usize| match by.filter(|(by, _)| *by == turn) {
                                Some((_, texts)) => of_none(texts),
                                None => Pred::Unknown,
                            };
                            out.of.extend(turns.iter().map(|t| (*t, open(*t))));
                        }
                        // Which one it is that is asked is not known, and it can
                        // be any of those around.
                        () if spread.over == Over::Any => {
                            let turns = self.turns().into_iter();
                            out.of.extend(turns.map(|t| (t, Pred::Unknown)));
                            out.more = true;
                        }
                        () => out.given.push(Pred::Unknown),
                    }
                }
            }
            // What a loop hands on beside them: a place, a key, a part.
            for turn in self.asked_beside(toks) {
                if !asked.contains(&turn) {
                    out.of.push((turn, Pred::Unknown));
                }
            }
            out.more |= before == (out.of.len(), out.given.len());
        }
        out
    }

    /// Whether `toks` asks if a project is there and nothing else, and what it is
    /// where there is one: `p`, `p != null`, `!(p == null)`.
    fn asked_if_there(&self, toks: &[Tok]) -> Option<bool> {
        let (mut toks, mut holds) = (toks, true);
        loop {
            match toks {
                [not, rest @ ..] if not.is_p('!') => (toks, holds) = (rest, !holds),
                [open, inner @ .., close] if open.is_p('(') && close.is_p(')') => {
                    let mut depth = 0i32;
                    let whole = inner.iter().all(|t| {
                        depth += i32::from(t.is_p('(')) - i32::from(t.is_p(')'));
                        depth >= 0
                    });
                    if !whole {
                        return None;
                    }
                    toks = inner;
                }
                _ => break,
            }
        }
        let name = match toks {
            [name] if !self.kotlin => name,
            [name, sign, equal, null] if equal.is_p('=') && null.is_id("null") => {
                if sign.is_p('=') {
                    holds = !holds;
                } else if !sign.is_p('!') {
                    return None;
                }
                name
            }
            _ => return None,
        };
        // The root project has no `parent`.
        let is_one = name.kind == Kind::Ident && !name.is_id("parent");
        (is_one && self.project_named(&name.text).is_some()).then_some(holds)
    }

    /// `toks` without the first part of `p != null && x` and `p == null || x`:
    /// what is asked of one that is there.
    fn of_one_there<'c>(&self, toks: &'c [Tok]) -> &'c [Tok] {
        let sign = |c: char| {
            let twice = |k: &usize| toks[*k].is_p(c) && toks.get(k + 1).is_some_and(|t| t.is_p(c));
            (1..toks.len().min(6)).find(twice)
        };
        let of = |at: Option<usize>, there: bool| {
            let at = at?;
            let rest = toks.get(at + 2..).filter(|rest| !rest.is_empty())?;
            (self.asked_if_there(&toks[..at]) == Some(there)).then_some(rest)
        };
        of(sign('&'), true)
            .or_else(|| of(sign('|'), false))
            .unwrap_or(toks)
    }

    /// Whether the name or the path of a project is asked for in `toks`, and
    /// nothing else that is not known.
    fn asks_the_name(&self, toks: &[Tok]) -> bool {
        const NAMES: &[&str] = &["name", "path", "getName", "getPath"];
        let all = with_templates(toks, self.kotlin);
        let all = all.as_deref().unwrap_or(toks);
        let is = |k: usize, c: char| all.get(k).is_some_and(|t| t.is_p(c));
        let asks = all.iter().enumerate().any(|(k, t)| {
            let of = k > 0 && is(k - 1, '.');
            let of_the_project = k > 1 && all[k - 2].is_id("project") && (k < 3 || !is(k - 3, '.'));
            NAMES.iter().any(|name| t.is_id(name))
                && (!of || of_the_project)
                && (of || !self.is_declared(&t.text))
        });
        asks && !self.asks_others(toks, |name| name == "project" || NAMES.contains(&name))
    }

    /// Whether `toks` has a name that is not known and that `known` does not
    /// have.
    fn asks_others(&self, toks: &[Tok], known: impl Fn(&str) -> bool) -> bool {
        const WORDS: &[&str] = &["in", "is", "true", "false", "null", "listOf", "setOf"];
        // What stands in a pattern is none: `n ==~ /a.*/`.
        let mut plain = Vec::with_capacity(toks.len());
        let mut within = false;
        for (k, t) in toks.iter().enumerate() {
            if t.is_p('/') && !self.kotlin {
                within = !within && k > 0 && toks[k - 1].is_p('~');
            } else if !within {
                plain.push(t.clone());
            }
        }
        self.names_in(&plain).iter().any(|name| {
            !known(name)
                && !name.starts_with(char::is_uppercase)
                && !WORDS.contains(&name.as_str())
                && self.constant(name, 0).is_none()
        })
    }

    /// Whether a text in `toks` is filled in with a name that no variable of the
    /// script is, and is a property then.
    pub(super) fn fills_in(&self, toks: &[Tok]) -> bool {
        let all = with_templates(toks, self.kotlin);
        let more = all.as_deref().and_then(|all| all.get(toks.len()..));
        more.is_some_and(|more| {
            self.names_in(more)
                .iter()
                .any(|name| !self.is_declared(name) && name != "it")
        })
    }

    /// The loops that `toks` asks something of which goes by the element, and is
    /// neither the project nor the text itself: `i` of `eachWithIndex { p, i ->`,
    /// and `it` in `name.let { ... }`.
    fn asked_beside(&self, toks: &[Tok]) -> Vec<usize> {
        const NAMES: &[&str] = &["name", "path", "displayName", "projectDir"];
        let mut out = Vec::new();
        for name in self.names_in(toks) {
            let has = |b: &&Meaning| {
                b.named.iter().any(|(known, _)| *known == name)
                    || (name == "it" && b.closure && b.named.is_empty() && b.it.is_some())
            };
            let Some(block) = self.open.iter().rev().find(has) else {
                continue;
            };
            let of = block.named.iter().find(|(known, _)| *known == name);
            let thing = of.map(|(_, thing)| thing).or(block.it.as_ref());
            if matches!(thing, Some(Thing::Project(_) | Thing::Texts(..))) {
                continue;
            }
            if block.turn {
                out.push(block.open);
                continue;
            }
            let (own, _) = self.own_project();
            let head = self.toks.get(self.start_of(block.open)..block.open);
            let head = head.unwrap_or_default();
            if head.iter().any(|t| NAMES.iter().any(|name| t.is_id(name))) {
                let asks = self.asks_of(head, Some(&own));
                out.extend(
                    asks.iter()
                        .filter_map(|place| place.spread.as_ref())
                        .flat_map(goes_by),
                );
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// The names in `toks` that are no members, those in texts too, each once.
    fn names_in(&self, toks: &[Tok]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let all = with_templates(toks, self.kotlin);
        for (k, t) in all.as_deref().unwrap_or(toks).iter().enumerate() {
            let member = k > 0 && all.as_deref().unwrap_or(toks)[k - 1].is_p('.');
            if t.kind == Kind::Ident && !member && !out.contains(&t.text) {
                out.push(t.text.clone());
            }
        }
        out
    }

    /// What `toks` says of the texts of the loops that it asks.
    fn asked_of_texts(&self, toks: &[Tok]) -> Vec<(usize, Pred)> {
        let mut loops: Vec<(String, usize, Vec<String>)> = Vec::new();
        for name in self.names_in(toks) {
            if let Some(Thing::Texts(all, Some(turn))) = self.thing_named(&name) {
                loops.push((name, turn, all));
            }
        }
        if loops.is_empty() {
            return Vec::new();
        }
        let expr = condition_of(toks, self.kotlin);
        let expr = expr.filter(|_| !self.has_own_calls(toks));
        let is_a_loop = |name: &str| loops.iter().any(|(known, _, _)| known == name);
        // So is a project that goes by one: `p.name == n`.
        let of_a_loop = |name: &str| {
            let spread = self.project_named(name).and_then(|place| place.spread);
            is_a_loop(name) || spread.is_some_and(|spread| !goes_by(&spread).is_empty())
        };
        let asks = self.has_own_calls(toks) || self.asks_others(toks, of_a_loop);
        let constant = |name: &str, depth: usize| self.constant(name, depth);
        let of = |(_, turn, all): &(String, usize, Vec<String>)| {
            let (mut yes, mut open) = (Vec::new(), Vec::new());
            for text in all {
                let known = expr.as_ref().filter(|_| all.len() <= MAX_TEXTS);
                let is = known.and_then(|e| {
                    // Another name of the same loop has the same text.
                    let of_the_loop = |other: &str| {
                        let same = loops.iter().any(|(n, t, _)| n == other && t == turn);
                        same.then(|| Known::Text(text.clone(), false))
                    };
                    let names = |other: &str, depth: usize| match of_the_loop(other) {
                        Some(text) => Some(text),
                        None if is_a_loop(other) => None,
                        None => constant(other, depth),
                    };
                    truth(&known_of(e, self.kotlin, &names, 0)?, self.kotlin)
                });
                match is {
                    Some(true) => yes.push(text.clone()),
                    Some(false) => {}
                    None => open.push(text.clone()),
                }
            }
            (*turn, Pred::Among { yes, open, asks })
        };
        let mut out: Vec<(usize, Pred)> = Vec::new();
        for one in &loops {
            if !out.iter().any(|(turn, _)| *turn == one.1) {
                out.push(of(one));
            }
        }
        out
    }

    /// The text or the texts that a variable of the script always is.
    fn constant(&self, name: &str, depth: usize) -> Option<Known> {
        if depth > 4 || self.is_a_parameter(name) {
            return None;
        }
        let (a, b) = self.one_value(name).or_else(|| self.one_extra(name))?;
        let e = condition_of(self.toks.get(a..b.min(a + MAX_VALUE))?, self.kotlin)?;
        let names = |other: &str, depth: usize| self.constant(other, depth);
        known_of(&e, self.kotlin, &names, depth + 1)
    }

    /// What is not known of the elements of the loop at `turn`, though the script
    /// says it: `for (n in ["a", "b"]) { if (n == "a") break`.
    pub(super) fn by_order(&self, block: &Meaning) -> Pred {
        let names = match &block.names {
            Names::Of(thing) => Some(thing),
            Names::Around => None,
        };
        let named = block.named.iter().map(|(_, thing)| thing);
        for thing in names.into_iter().chain(&block.it).chain(named) {
            if let Thing::Texts(all, Some(turn)) = thing
                && *turn == block.open
            {
                return Pred::Among {
                    yes: Vec::new(),
                    open: all.clone(),
                    asks: false,
                };
            }
        }
        Pred::Unknown
    }

    /// The texts that are left of those of the loop `turn` where the token that
    /// is read is. `None`: that is not known.
    pub(super) fn left(&self, turn: usize, texts: &[String]) -> Option<Vec<String>> {
        let preds = self.met_by(turn);
        let mut out = Vec::new();
        for text in texts {
            if holds_all(&preds, text)? {
                out.push(text.clone());
            }
        }
        Some(out)
    }

    /// Those of `texts` that `body` holds of, or what it makes of each, where
    /// `it` is the name of the text.
    pub(super) fn each_text(
        &self,
        texts: &[String],
        it: &str,
        body: &[Tok],
        filters: bool,
        not: bool,
    ) -> Option<Vec<String>> {
        let e = condition_of(body, self.kotlin)?;
        let mut out = Vec::new();
        for text in texts {
            let names = |name: &str, depth: usize| match name == it {
                true => Some(Known::Text(text.clone(), false)),
                false => self.constant(name, depth),
            };
            let of = known_of(&e, self.kotlin, &names, 0)?;
            if filters {
                out.extend((truth(&of, self.kotlin)? != not).then(|| text.clone()));
            } else if let Known::Text(of, _) = of {
                out.push(of);
            } else {
                return None;
            }
        }
        Some(out)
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
            // Behind the parameters of a closure, or what a branch is for.
            let arrow = self.is(next, '>') && next > 0 && self.is(next - 1, '-');
            if arrow || (open.is_none() && self.tok(next).is_some_and(is_group)) {
                break;
            }
            at = next;
            if stmt_start(self.toks, at) {
                break;
            }
        }
        at
    }

    /// `toks` with the variables of the loops around as their values:
    /// `def isBom = name.endsWith("-bom")`. One that has several is as good as
    /// `displayName =~ x`.
    fn with_values(&self, toks: &Rc<Vec<Tok>>) -> Rc<Vec<Tok>> {
        let from = self.open.iter().find(|b| b.turn || b.closure);
        let from = from.map_or(0, |b| b.open);
        let mut out = toks.clone();
        // The value of one can have others in it.
        for round in 0..=MAX_VALUES {
            match self.with_values_once(&out, from, round < MAX_VALUES) {
                Some(more) => out = Rc::new(more),
                None => break,
            }
        }
        out
    }

    fn with_values_once(&self, toks: &[Tok], from: usize, known: bool) -> Option<Vec<Tok>> {
        let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
        let own = |k: usize, t: &Tok| {
            let member = k.checked_sub(1).is_some_and(|k| is(k, '.'));
            t.kind == Kind::Ident && !member && !is(k + 1, '(')
        };
        // Those that a text is filled in with count as they are.
        let filled = with_templates(toks, self.kotlin);
        let filled = filled.as_deref().and_then(|all| all.get(toks.len()..));
        let mut out: Vec<Tok> = Vec::new();
        let mut found = false;
        let sign = |c: &str, line: u32| Tok {
            kind: Kind::Punct,
            text: c.to_string(),
            line,
            interp: false,
        };
        let any = |out: &mut Vec<Tok>, line: u32| {
            let name = |text: &str| Tok {
                kind: Kind::Ident,
                ..sign(text, line)
            };
            out.extend([sign("(", line), name("displayName"), sign("=", line)]);
            out.extend([sign("~", line), name("x"), sign(")", line)]);
        };
        for t in filled.unwrap_or_default() {
            let of = self
                .declared_after(&t.text, from)
                .filter(|_| t.kind == Kind::Ident);
            let is_done = toks.iter().any(|t| t.is_p('~'));
            if of.is_some() && !is_done && self.asks_with(&t.text, 0) {
                any(&mut out, t.line);
                out.extend([sign("|", t.line), sign("|", t.line)]);
                found = true;
            }
        }
        for (k, t) in toks.iter().enumerate() {
            let declared = Some(t).filter(|t| own(k, t));
            let at = declared.and_then(|t| self.declared_after(&t.text, from));
            // One that is a project stands for itself.
            let is_one = || matches!(self.thing_named(&t.text), Some(Thing::Project(_)));
            if at.is_none() || is_one() {
                out.push(t.clone());
                continue;
            }
            found = true;
            let value = self
                .one_value(&t.text)
                .and_then(|(a, b)| self.toks.get(a..b));
            match value.filter(|value| known && value.len() <= MAX_VALUE) {
                Some(value) => {
                    let alone = is_a_chain(value) || is_a_list(value);
                    out.extend((!alone).then(|| sign("(", t.line)));
                    out.extend_from_slice(value);
                    out.extend((!alone).then(|| sign(")", t.line)));
                }
                None => any(&mut out, t.line),
            }
            if out.len() > MAX_LONG {
                let mut out = Vec::new();
                any(&mut out, t.line);
                return Some(out);
            }
        }
        found.then_some(out)
    }

    /// Whether the value of a variable goes by the project or by the loop that
    /// it is in.
    fn asks_with(&self, name: &str, depth: usize) -> bool {
        let Some(value) = (self.one_value(name)).and_then(|(a, b)| self.toks.get(a..b)) else {
            return true;
        };
        let (own, _) = self.own_project();
        depth > MAX_VALUES
            || value.len() > MAX_VALUE
            || !self.asks_of(value, Some(&own)).is_empty()
            || self.asked_if_there(value).is_some()
            || self.names_in(value).iter().any(|other| {
                matches!(self.thing_named(other), Some(Thing::Texts(_, Some(_))))
                    || (other != name
                        && self.declared_after(other, 0).is_some()
                        && self.asks_with(other, depth + 1))
            })
    }

    /// The project that names without a receiver are of, and whether that is
    /// known of `name` itself: a configuration or a task has one too.
    pub(super) fn own_project(&self) -> (Place, bool) {
        let mut sure = true;
        for block in self.meanings() {
            let Names::Of(thing) = &block.names else {
                continue;
            };
            match thing {
                Thing::Project(place) => return (place.clone(), sure),
                Thing::Unknown => return (Place::any(), false),
                Thing::Dependencies(_)
                | Thing::Constraints(_)
                | Thing::Strategy(..)
                | Thing::Plugins(_)
                | Thing::Build
                | Thing::Texts(..) => {}
                Thing::Configurations(_)
                | Thing::Configuration(..)
                | Thing::Children(_)
                | Thing::Entry(_)
                | Thing::Apart
                | Thing::Other => sure &= block.nameless,
            }
        }
        (Place::own(), sure)
    }

    // --------------------------------------------------------- what holds

    /// What decides if the token that is read is run, those of blocks and
    /// those that hold up to some token.
    fn guards(&self) -> impl Iterator<Item = &Guard> {
        let at = self.at.get();
        let holds = move |mark: &&Mark| mark.from <= at && at < mark.until;
        let of_blocks = self.open.iter().flat_map(move |block| {
            let marks = block.marks.iter().filter(holds).map(|mark| &mark.guard);
            block.guard.iter().chain(marks)
        });
        let marks = self.marks.iter().filter(holds).map(|mark| &mark.guard);
        marks.chain(of_blocks)
    }

    /// Whether the token that is read is in a closure which may run when the
    /// loop at `turn` is at its last element. In Groovy the variable of a `for`
    /// is one for all of them, and what is run later finds the last one in it.
    fn is_later(&self, turn: usize) -> bool {
        const NOW: &[&str] = &[
            "with",
            "tap",
            "project",
            "configure",
            "allprojects",
            "subprojects",
            "dependencies",
            "constraints",
            "configurations",
            "ext",
            "apply",
            "exclude",
        ];
        let mut inner = self.open.iter().skip_while(|b| b.open != turn);
        let of = inner.next().filter(|b| b.name == "for" && !self.kotlin);
        let now = |b: &Meaning| {
            let name = b.name.as_str();
            !b.closure || b.turn || NOW.contains(&name) || EACH.contains(&name)
        };
        of.is_some() && !inner.all(now)
    }

    /// What the element of the loop `turn` has to meet at the token that is
    /// read.
    fn met_by(&self, turn: usize) -> Vec<Pred> {
        if self.is_later(turn) {
            return vec![Pred::Unknown];
        }
        let head = self.head(self.at.get()).map(|cond| self.guard(&[cond]));
        let mut out: Vec<Pred> = Vec::new();
        for guard in self.guards().chain(&head) {
            for (_, pred) in guard.of.iter().filter(|(of, _)| *of == turn) {
                if out.len() == MAX_ONLY {
                    self.cap(self.at.get());
                    return vec![Pred::Unknown];
                }
                if !out.contains(pred) {
                    out.push(pred.clone());
                }
            }
        }
        out
    }

    /// `place` with all that decides on it where the token that is read is.
    pub(super) fn held(&self, place: Place) -> Place {
        let mut place = place;
        let Some(spread) = &mut place.spread else {
            return place;
        };
        if let Some(turn) = spread.turn {
            let more = self.met_by(turn).into_iter().map(Rc::new);
            spread.only.extend(more);
        }
        if let Some((turn, texts)) = spread.by.take() {
            let preds = self.met_by(turn);
            let paths = match &mut spread.over {
                Over::Only(paths) if spread.from.is_empty() => paths,
                _ => &mut spread.from,
            };
            let mut sure = Vec::new();
            let mut open = false;
            let (mut kept, mut left) = (Vec::new(), Vec::new());
            // Those that are left stay with their texts, as more can hold for
            // them further in.
            let were_any = !texts.is_empty();
            for (path, text) in std::mem::take(paths).into_iter().zip(texts) {
                match holds_all(&preds, &text) {
                    Some(false) => continue,
                    Some(true) => sure.push(Text::Is(path.clone())),
                    None => open = true,
                }
                kept.push(path);
                left.push(text);
            }
            // Of those that something is counted from there have to be some.
            let none = kept.is_empty() && were_any;
            *paths = kept;
            if none {
                spread.over = Over::Only(Vec::new());
                spread.from = Vec::new();
            } else if open {
                let of_a_path = matches!(&spread.over, Over::Only(_)) && spread.from.is_empty();
                let absolute = sure
                    .iter()
                    .all(|t| matches!(t, Text::Is(p) if p.starts_with(':')));
                if of_a_path && absolute {
                    let of_these = Rc::new(perhaps(Pred::PathIn(sure)));
                    if !spread.only.contains(&of_these) {
                        spread.only.push(of_these);
                    }
                } else {
                    spread.partly = true;
                }
            }
            spread.by = Some((turn, left));
        }
        place
    }

    /// The same of what stands for projects.
    pub(super) fn held_thing(&self, thing: Thing) -> Thing {
        match thing {
            Thing::Project(p) => Thing::Project(self.held(p)),
            Thing::Dependencies(p) => Thing::Dependencies(self.held(p)),
            Thing::Constraints(p) => Thing::Constraints(self.held(p)),
            Thing::Plugins(p) => Thing::Plugins(self.held(p)),
            Thing::Configurations(p) => Thing::Configurations(self.held(p)),
            Thing::Configuration(p, w) => Thing::Configuration(self.held(p), w),
            Thing::Strategy(p, w) => Thing::Strategy(self.held(p), w),
            thing => thing,
        }
    }

    /// What has to hold for the token that is read to be run at all, where the
    /// statement is for `place`.
    pub(super) fn has_to_meet(&self, place: &Place) -> Vec<Pred> {
        let head = self.head(self.at.get()).map(|cond| self.guard(&[cond]));
        let all = || self.guards().chain(&head);
        let mut out: Vec<Pred> = Vec::new();
        for pred in all().flat_map(|guard| &guard.given) {
            if out.len() == MAX_ONLY {
                return vec![Pred::Unknown];
            }
            // The project of the script is there, whichever one is not.
            let absent = matches!(pred, Pred::Not(one) if **one == Pred::IfThere);
            if !out.contains(pred) && !(absent && place.spread.is_none()) {
                out.push(pred.clone());
            }
        }
        // Some element of each other loop has to come to it.
        let mut turns: Vec<usize> = all().flat_map(|g| g.of.iter().map(|(t, _)| *t)).collect();
        // One over nothing is not run at all.
        let nothing = |thing: &Thing| matches!(thing, Thing::Texts(all, Some(_)) if all.is_empty());
        let never = |b: &&Meaning| {
            b.turn && (b.it.iter().any(nothing) || b.named.iter().any(|(_, t)| nothing(t)))
        };
        turns.extend(self.open.iter().filter(never).map(|b| b.open));
        turns.sort_unstable();
        turns.dedup();
        let spread = place.spread.as_ref();
        let own = spread.and_then(|s| s.turn);
        let by = spread.and_then(|s| s.by.as_ref().map(|(turn, _)| *turn));
        let after = spread.is_some_and(|s| s.after);
        for turn in turns
            .into_iter()
            .filter(|t| Some(*t) != own && Some(*t) != by)
        {
            let block = self.open.iter().find(|b| b.open == turn);
            let things = block.into_iter().flat_map(|b| {
                let names = match &b.names {
                    Names::Of(thing) => Some(thing),
                    Names::Around => None,
                };
                names
                    .into_iter()
                    .chain(&b.it)
                    .chain(b.named.iter().map(|(_, t)| t))
            });
            let mut found = None;
            for thing in things {
                match thing {
                    Thing::Texts(all, Some(of)) if *of == turn => {
                        let preds = self.met_by(turn);
                        let is =
                            |is: Option<bool>| all.iter().any(|text| holds_all(&preds, text) == is);
                        // What asks for something else than the text is the same
                        // for each project, as `if (x)`.
                        found = Some(match () {
                            () if is(Some(true)) => None,
                            () if !is(None) => Some(Pred::One(Vec::new())),
                            () if preds.iter().any(asks_more) => None,
                            () => Some(Pred::Unknown),
                        });
                    }
                    thing => {
                        let of = place_of(thing)
                            .filter(|p| p.spread.as_ref().is_some_and(|s| s.turn == Some(turn)));
                        if let Some(Place {
                            spread: Some(_), ..
                        }) = &of
                        {
                            let held = of.map(|p| self.held(p)).and_then(|p| p.spread);
                            found = held.map(|spread| Some(Pred::Any(Rc::new(spread))));
                        }
                    }
                }
                if found.is_some() {
                    break;
                }
            }
            match found {
                Some(None) => {}
                // Which of them goes by the other one.
                Some(Some(Pred::Any(_))) if after => out.push(Pred::Unknown),
                Some(Some(pred)) => out.push(pred),
                None => out.push(Pred::Unknown),
            }
        }
        out
    }

    /// Keep what holds from here until the token `until`.
    fn mark(&mut self, conds: &[Cond], until: usize) {
        let guard = self.guard(conds);
        let from = self.at.get();
        let mark = Mark {
            from,
            until,
            guard,
            rest: false,
        };
        self.push_mark(mark, self.open.len());
    }

    /// Keep that more is said at the token `i` than is followed.
    pub(super) fn cap(&self, i: usize) {
        let line = self.tok(i).map_or(0, |t| t.line);
        self.capped.set(self.capped.get().or(Some(line)));
    }

    /// The marks of the block `level`, counted from 1; 0 is the script.
    fn marks_of(&mut self, level: usize) -> &mut Vec<Mark> {
        match level.checked_sub(1).and_then(|k| self.open.get_mut(k)) {
            Some(block) => &mut block.marks,
            None => &mut self.marks,
        }
    }

    /// Put a mark in the block `level`, counted from 1; 0 is the script.
    fn push_mark(&mut self, mark: Mark, level: usize) {
        let marks = self.marks_of(level);
        // Those that hold up to the end of the block are one.
        let whole = |m: &Mark| m.rest && m.until == usize::MAX && m.from <= mark.from;
        if mark.rest
            && mark.until == usize::MAX
            && marks.iter().filter(|m| whole(m)).count() > 1
            && let Some(first) = marks.iter().position(whole)
            && let Some(second) = (first + 1..marks.len()).find(|k| whole(&marks[*k]))
        {
            let more = marks.remove(second);
            marks[first].from = marks[first].from.max(more.from);
            if !marks[first].guard.add(more.guard) {
                self.cap(self.at.get());
            }
        }
        let marks = self.marks_of(level);
        if marks.len() < MAX_MARKS {
            marks.push(mark);
            return;
        }
        // One in another without end: what holds of any may hold of all.
        let until = marks.iter().map(|m| m.until).max().unwrap_or(mark.until);
        let mut guard = Guard::default();
        for one in marks.drain(..).chain([mark]) {
            guard.add(one.guard);
        }
        guard.forget();
        self.cap(self.at.get());
        self.marks_of(level).push(Mark {
            from: 0,
            until,
            guard,
            rest: false,
        });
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
        // The block that it leaves.
        let level = self.open.iter().rposition(is_left).map_or(0, |k| k + 1);
        // A script in Kotlin cannot be left itself: it is a function that is not
        // seen as one, as in a class.
        if level == 0 && self.kotlin && word == "return" {
            return;
        }
        let mut left = Guard::default();
        let mut always = true;
        let outer = level.checked_sub(1).and_then(|k| self.open.get(k));
        let of_a_case = word == "break" && outer.is_some_and(|b| b.name == "switch");
        let marks = outer.map_or(&self.marks, |b| &b.marks);
        let here = |marks: &[Mark]| -> Vec<Mark> {
            let here = marks.iter().filter(|m| m.until > i && !m.rest);
            here.cloned().collect()
        };
        let mut own = here(marks);
        // The conditions of the case that is left are the first ones, and hold
        // up to where it ends.
        let mut until = usize::MAX;
        if of_a_case {
            until = own.iter().map(|m| m.until).max().unwrap_or(until);
            if !own.is_empty() {
                own.remove(0);
            }
        }
        for mark in own {
            always = false;
            left.add(mark.guard);
        }
        for block in self.open.get(level..).unwrap_or_default() {
            always = false;
            match &block.guard {
                Some(guard) => {
                    left.add(guard.clone());
                }
                // A loop or a closure, which can be run or not.
                None => left.more = true,
            }
            for mark in here(&block.marks) {
                left.add(mark.guard);
            }
        }
        let absent = Pred::Not(Rc::new(Pred::IfThere));
        let looks_first = left.given.contains(&absent);
        let is_there = left.given.contains(&Pred::IfThere);
        (left.given).retain(|pred| *pred != Pred::IfThere && *pred != absent);
        // `val x = name.y ?: return`
        let elvis = (i.checked_sub(2)).filter(|k| self.is(*k, '?') && self.is(k + 1, ':'));
        if let Some(elvis) = elvis {
            let of = self
                .toks
                .get(self.start_of(elvis)..elvis)
                .unwrap_or_default();
            let mut guard = self.guard(&[Cond::Either(Rc::new(of.to_vec()))]);
            guard.given.retain(|pred| *pred == Pred::Unknown);
            left.add(guard);
        } else if always && !of_a_case {
            // Nothing that follows is run at all.
            let turns = self.turns().into_iter();
            left.of.extend(turns.map(|turn| (turn, Pred::Unknown)));
            left.given.push(Pred::Unknown);
        }
        // Behind a `break` of a loop it goes by the order of the elements too.
        let by_order = word == "break" && !of_a_case;
        let not = |all: Vec<Pred>, more: bool| {
            if all.len() > MAX_CONDS {
                return Pred::Unknown;
            }
            let not = Pred::Not(Rc::new(Pred::All(Rc::new(all))));
            if more { perhaps(not) } else { not }
        };
        let mut turns: Vec<usize> = left.of.iter().map(|(turn, _)| *turn).collect();
        turns.sort_unstable();
        turns.dedup();
        // One that goes by two of them is not told apart.
        let twice = turns
            .iter()
            .filter(|turn| self.is_said_twice(**turn, &left));
        let sides = turns.len() - twice.count() + usize::from(!left.given.is_empty());
        let more = left.more || sides > 1;
        if sides == 0 && !looks_first && !is_there {
            return;
        }
        let mut rest = Guard::default();
        // `if (p == null) return` looks if it is there for what follows, and
        // behind `if (p != null) return` it is not.
        if looks_first {
            rest.given.push(Pred::IfThere);
        } else if sides == 0 {
            rest.given.push(absent);
        }
        for turn in turns {
            let of = left.of.iter().filter(|(of, _)| *of == turn);
            let of = of.map(|(_, pred)| pred.clone()).collect();
            let block = self.open.iter().find(|b| b.open == turn && by_order);
            let pred = block.map(|block| self.by_order(block));
            rest.of.push((turn, pred.unwrap_or_else(|| not(of, more))));
        }
        if !left.given.is_empty() {
            rest.given.push(if by_order {
                Pred::Unknown
            } else {
                not(left.given, more)
            });
        }
        // The branch that leaves ends here.
        let mark = Mark {
            from: self.end_of(i),
            until,
            guard: rest,
            rest: true,
        };
        self.push_mark(mark, level);
    }

    /// Whether all that `left` has of the element of the block `turn` is there
    /// for the text of a loop around too, which the element is made of:
    /// `project(":$n").with { if (name == "a") return`.
    fn is_said_twice(&self, turn: usize, left: &Guard) -> bool {
        let block = self.open.iter().find(|b| b.open == turn);
        let place = block.and_then(|b| match &b.names {
            Names::Of(thing) => place_of(thing),
            Names::Around => b.it.as_ref().and_then(place_of),
        });
        let Some(Spread {
            over: Over::Only(_),
            from,
            by: Some((outer, _)),
            ..
        }) = place.and_then(|place| place.spread)
        else {
            return false;
        };
        let of = |turn: usize| left.of.iter().filter(move |(of, _)| *of == turn);
        from.is_empty()
            && of(turn).count() == of(outer).count()
            && !of(turn).any(|(_, pred)| *pred == Pred::Unknown)
    }
}

impl Guard {
    /// Hold to what `more` says too. Whether all of it is kept.
    fn add(&mut self, more: Guard) -> bool {
        for one in more.of {
            if !self.of.contains(&one) {
                self.of.push(one);
            }
        }
        for one in more.given {
            if !self.given.contains(&one) {
                self.given.push(one);
            }
        }
        self.more |= more.more;
        let whole = self.of.len() + self.given.len() <= MAX_ONLY;
        if !whole {
            self.forget();
        }
        whole
    }

    /// Keep only that something decides.
    fn forget(&mut self) {
        let mut turns: Vec<usize> = self.of.iter().map(|(turn, _)| *turn).collect();
        turns.sort_unstable();
        turns.dedup();
        self.of = turns
            .into_iter()
            .map(|turn| (turn, Pred::Unknown))
            .collect();
        if !self.given.is_empty() {
            self.given = vec![Pred::Unknown];
        }
    }
}

/// Whether the name or the path of a project is asked for.
fn names_one(pred: &Pred) -> bool {
    match pred {
        Pred::Has(..) | Pred::Unknown => false,
        Pred::Not(one) => names_one(one),
        Pred::All(all) => all.iter().any(names_one),
        Pred::One(all) => all.iter().any(names_one),
        _ => true,
    }
}

/// Whether something else than the text of the loop is asked for.
fn asks_more(pred: &Pred) -> bool {
    match pred {
        Pred::Among { asks, .. } => *asks,
        Pred::Not(one) => asks_more(one),
        Pred::All(all) => all.iter().any(asks_more),
        Pred::One(all) => all.iter().any(asks_more),
        _ => true,
    }
}

/// Whether a value is one name, text or call: `a.b("x")`.
fn is_a_chain(value: &[Tok]) -> bool {
    let mut depth = 0usize;
    let mut part = false;
    for t in value {
        if t.is_p(')') {
            depth = depth.saturating_sub(1);
        } else if depth > 0 {
            depth += usize::from(t.is_p('('));
        } else if t.is_p('(') && part {
            depth = 1;
        } else if part == t.is_p('.') && (!part || t.is_p('.')) {
            part = !part && matches!(t.kind, Kind::Ident | Kind::Str);
            if !part && !t.is_p('.') {
                return false;
            }
        } else {
            return false;
        }
    }
    part && depth == 0
}

/// Whether a value is a list that is written out: `["a"]`, `listOf("a")`.
fn is_a_list(value: &[Tok]) -> bool {
    let inner = match value {
        [open, inner @ .., close] if open.is_p('[') && close.is_p(']') => inner,
        [make, open, inner @ .., close]
            if ["listOf", "setOf"].iter().any(|n| make.is_id(n))
                && open.is_p('(')
                && close.is_p(')') =>
        {
            inner
        }
        _ => return false,
    };
    (inner.iter()).all(|t| matches!(t.kind, Kind::Ident | Kind::Str) || t.is_p(','))
}

/// Whether a text of a loop meets `pred`. `None`: that is not known.
fn holds(pred: &Pred, text: &str) -> Option<bool> {
    match pred {
        Pred::Among { yes, .. } if yes.iter().any(|t| t == text) => Some(true),
        Pred::Among { open, .. } if open.iter().any(|t| t == text) => None,
        Pred::Among { .. } => Some(false),
        Pred::Not(one) => holds(one, text).map(|is| !is),
        Pred::All(all) => holds_all(all, text),
        Pred::One(all) => {
            let mut known = Some(false);
            for one in all {
                match holds(one, text) {
                    Some(true) => return Some(true),
                    Some(false) => {}
                    None => known = None,
                }
            }
            known
        }
        _ => None,
    }
}

/// The loops that decide which projects these are.
fn goes_by(spread: &Spread) -> Vec<usize> {
    let by = spread.by.as_ref().map(|(turn, _)| *turn);
    spread.turn.into_iter().chain(by).collect()
}

/// That it is not known which of `texts` meet a condition on the project that
/// each of them is of.
fn of_none(texts: &[String]) -> Pred {
    Pred::Among {
        yes: Vec::new(),
        open: texts.to_vec(),
        asks: false,
    }
}

/// What `pred` says of the projects `paths` as a condition on `texts`, each of
/// which is what the path beside it is made of.
fn of_paths(pred: &Pred, paths: &[String], texts: &[String]) -> Pred {
    if paths.len() != texts.len() {
        return Pred::Unknown;
    }
    let (mut yes, mut open) = (Vec::new(), Vec::new());
    for (path, text) in paths.iter().zip(texts) {
        match of_a_path(pred, path) {
            Some(true) => yes.push(text.clone()),
            Some(false) => {}
            None => open.push(text.clone()),
        }
    }
    let asks = false;
    Pred::Among { yes, open, asks }
}

/// Whether the project at `path` meets `pred`, as far as its path says it.
fn of_a_path(pred: &Pred, path: &str) -> Option<bool> {
    let name = path.rsplit(':').next().filter(|name| !name.is_empty())?;
    let whole = path.starts_with(':').then_some(path);
    let is = |text: &Text, own: Option<&str>| match text {
        Text::Is(text) => Some(text == own?),
        Text::Of(_) => None,
    };
    // Whether one is as `want`: not known if none is and one is not known.
    fn any(all: impl Iterator<Item = Option<bool>>, want: bool) -> Option<bool> {
        let all: Vec<Option<bool>> = all.collect();
        match all.contains(&Some(want)) {
            true => Some(want),
            false => (!all.contains(&None)).then_some(!want),
        }
    }
    match pred {
        Pred::Name(text) => is(text, Some(name)),
        Pred::Path(text) => is(text, whole),
        Pred::NameIn(Ok(all)) => any(all.iter().map(|text| is(text, Some(name))), true),
        Pred::PathIn(all) => any(all.iter().map(|text| is(text, whole)), true),
        Pred::NameStarts(text) => Some(name.starts_with(text.as_str())),
        Pred::NameEnds(text) => Some(name.ends_with(text.as_str())),
        Pred::NameHas(text) => Some(name.contains(text.as_str())),
        Pred::Not(one) => of_a_path(one, path).map(|is| !is),
        Pred::All(all) => any(all.iter().map(|one| of_a_path(one, path)), false),
        Pred::One(all) => any(all.iter().map(|one| of_a_path(one, path)), true),
        Pred::IfThere => Some(true),
        Pred::NameIn(Err(_))
        | Pred::Any(_)
        | Pred::Has(..)
        | Pred::Among { .. }
        | Pred::Unknown => None,
    }
}

fn holds_all(all: &[Pred], text: &str) -> Option<bool> {
    let mut known = Some(true);
    for one in all {
        match holds(one, text) {
            Some(false) => return Some(false),
            Some(true) => {}
            None => known = None,
        }
    }
    known
}

/// What a value of the script is, as far as a condition on texts goes.
#[derive(Debug, Clone, PartialEq)]
enum Known {
    /// A text, and whether it is one of Groovy's with values in it.
    Text(String, bool),
    Texts(Vec<String>),
    Flag(bool),
    Number(i64),
    Null,
}

/// The expression that all of `toks` is.
fn condition_of(toks: &[Tok], kotlin: bool) -> Option<Expr> {
    match &parsed(toks, kotlin)[..] {
        [Stmt::Expr(e)] => Some(e.clone()),
        _ => None,
    }
}

fn truth(of: &Known, kotlin: bool) -> Option<bool> {
    match of {
        Known::Flag(is) => Some(*is),
        // Only Groovy asks that of anything else.
        _ if kotlin => None,
        Known::Text(text, _) => Some(!text.is_empty()),
        Known::Texts(all) => Some(!all.is_empty()),
        Known::Number(n) => Some(*n != 0),
        Known::Null => Some(false),
    }
}

/// The value of an expression, where all that it has are texts. `names`: what a
/// name is, by how deep one goes into another.
fn known_of(
    e: &Expr,
    kotlin: bool,
    names: &dyn Fn(&str, usize) -> Option<Known>,
    depth: usize,
) -> Option<Known> {
    let of = |e: &Expr| known_of(e, kotlin, names, depth);
    Some(match e {
        Expr::Text(parts, filled) => {
            let mut out = String::new();
            for part in parts {
                match part {
                    Piece::Text(text) => out.push_str(text),
                    Piece::Of(e) => match of(e)? {
                        Known::Text(text, _) => out.push_str(&text),
                        Known::Number(n) => out.push_str(&n.to_string()),
                        _ => return None,
                    },
                }
            }
            Known::Text(out, *filled && !kotlin)
        }
        Expr::Number(n) => Known::Number(*n),
        Expr::Flag(is) => Known::Flag(*is),
        Expr::Null => Known::Null,
        Expr::Name(name) => names(name, depth)?,
        Expr::List(all) => {
            let mut out = Vec::new();
            for arg in all.iter() {
                match of(&arg.value)? {
                    Known::Text(text, false) if !arg.spread && arg.name.is_none() => out.push(text),
                    _ => return None,
                }
            }
            Known::Texts(out)
        }
        Expr::Not(e) => Known::Flag(!truth(&of(e)?, kotlin)?),
        Expr::Two(Op::And | Op::Or, a, b) => {
            let ends = matches!(e, Expr::Two(Op::Or, ..));
            let is = |e: &Expr| of(e).and_then(|of| truth(&of, kotlin));
            match (is(a), is(b)) {
                (Some(is), _) | (_, Some(is)) if is == ends => Known::Flag(ends),
                (Some(_), Some(_)) => Known::Flag(!ends),
                _ => return None,
            }
        }
        Expr::Two(op @ (Op::Is | Op::IsNot), a, b) => {
            let is = match (of(a)?, of(b)?) {
                (Known::Text(a, _), Known::Text(b, _)) => a == b,
                (Known::Number(a), Known::Number(b)) => a == b,
                (Known::Flag(a), Known::Flag(b)) => a == b,
                (Known::Null, Known::Null) => true,
                (Known::Null, _) | (_, Known::Null) => false,
                _ => return None,
            };
            Known::Flag(is == (*op == Op::Is))
        }
        Expr::Two(op @ (Op::In | Op::NotIn), one, all) => {
            let is = among(&of(all)?, &of(one)?, kotlin)?;
            Known::Flag(is == (*op == Op::In))
        }
        Expr::Two(Op::Plus, a, b) => match (of(a)?, of(b)?) {
            (Known::Text(a, _), Known::Text(b, _)) => Known::Text(a + &b, false),
            (Known::Texts(mut a), Known::Texts(b)) => {
                a.extend(b);
                Known::Texts(a)
            }
            (Known::Texts(mut a), Known::Text(b, false)) => {
                a.push(b);
                Known::Texts(a)
            }
            _ => return None,
        },
        Expr::Choice(cond, a, b) => match truth(&of(cond)?, kotlin)? {
            true => of(a)?,
            false => of(b)?,
        },
        Expr::As(e, to) if to == "String" || to.starts_with("List") || to.starts_with("Set") => {
            of(e)?
        }
        Expr::Call(None, name, args)
            if kotlin && ["listOf", "setOf", "arrayOf"].contains(&name.as_str()) =>
        {
            of(&Expr::List(args.clone()))?
        }
        Expr::Call(Some((on, Dot::Plain)), name, args) => {
            let on = of(on)?;
            let args: Option<Vec<Known>> = args
                .iter()
                .map(|arg| of(&arg.value).filter(|_| arg.name.is_none() && !arg.spread))
                .collect();
            match (&on, name.as_str(), &args?[..]) {
                (Known::Texts(_), "contains", [one]) => Known::Flag(among(&on, one, kotlin)?),
                (Known::Texts(all), "isEmpty", []) => Known::Flag(all.is_empty()),
                (Known::Texts(_), "toSet" | "toList", []) => on.clone(),
                (Known::Text(text, _), "isEmpty", []) => Known::Flag(text.is_empty()),
                (Known::Text(text, _), "toString", []) => Known::Text(text.clone(), false),
                (Known::Text(a, false), "equals", [Known::Text(b, false)]) => Known::Flag(a == b),
                (Known::Text(a, _), "startsWith", [Known::Text(b, _)]) => {
                    Known::Flag(a.starts_with(b.as_str()))
                }
                (Known::Text(a, _), "endsWith", [Known::Text(b, _)]) => {
                    Known::Flag(a.ends_with(b.as_str()))
                }
                (Known::Text(a, _), "contains", [Known::Text(b, _)]) => {
                    Known::Flag(a.contains(b.as_str()))
                }
                _ => return None,
            }
        }
        _ => return None,
    })
}

/// Whether `one` is in the list or the text `all`.
fn among(all: &Known, one: &Known, kotlin: bool) -> Option<bool> {
    match (all, one) {
        // A text with values in it is equal to no other one there.
        (Known::Texts(all), Known::Text(one, false)) => Some(all.contains(one)),
        (Known::Text(all, _), Known::Text(one, _)) if kotlin => Some(all.contains(one.as_str())),
        _ => None,
    }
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
