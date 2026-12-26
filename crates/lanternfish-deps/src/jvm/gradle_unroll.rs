//! What a settings script says in loops and functions, written out.
//!
//! `['a', 'b'].each { include "x-$it" }` says the same as `include "x-a"` and
//! `include "x-b"`, and a call of `def module(n) { include n }` the same as the
//! body of it. Here the tokens of a script are replaced by those that say so
//! without the loop, the function or the variable, so that what reads the
//! script has to know plain statements only.
//!
//! Only what is written out in the script itself is followed: texts, lists and
//! maps of them, variables that are given such a value once, and functions of
//! the script that are called as a statement. All else stays as it stands.

use std::collections::{HashMap, HashSet};

use super::gradle::{
    Kind, NO_MATCH, Tok, call_args, lex, logical_end, matching, split_commas, stmt_start,
};

/// Most tokens that are written for one script, beside those that it has.
const MAX_WRITTEN: usize = 200_000;

/// How deep loops and calls are followed into one another.
const MAX_DEPTH: usize = 8;

/// How many closures with names of their own stand in one another.
const MAX_OWN: usize = 64;

/// Stands for a value that is not known.
pub(super) const UNREAD: &str = "\u{E001}";

/// Words that declare a variable.
const DECLARES: &[&str] = &["def", "val", "var", "final", "String", "List", "Map"];

/// Statements with a block, which has the names of the block around it.
const STATEMENTS: &[&str] = &[
    "if", "else", "for", "while", "do", "when", "switch", "try", "catch", "finally",
];

/// What leaves a loop or a function before its end.
const LEAVES: &[&str] = &["return", "break", "continue", "throw"];

/// What a function has to say to be of interest.
const SAYS: &[&str] = &[
    "include",
    "includeFlat",
    "name",
    "projectDir",
    "setName",
    "setProjectDir",
    "apply",
];

/// A script, written out.
pub(super) struct Written {
    pub toks: Vec<Tok>,
    /// From here on it says again what a function or a callback can say at any
    /// time later.
    pub late: usize,
}

/// A value that is put in the place of a name.
#[derive(Debug, Clone)]
enum Value {
    Text(String),
    /// An expression that only reads: `project(":a")`.
    Expr(Vec<Tok>),
    Entry(Box<Value>, Box<Value>),
    Unread,
}

/// A list or a map that is written out.
type List = Vec<Value>;

struct Function {
    name: String,
    params: Vec<(String, Option<Vec<Tok>>)>,
    /// Where all of it stands, and its body.
    all: (usize, usize),
    body: (usize, usize),
}

struct Writer {
    kotlin: bool,
    left: usize,
    /// The functions of the script that can be followed, with what they say.
    functions: HashMap<String, (Function, Vec<Tok>)>,
    /// Those that are being followed.
    within: Vec<String>,
}

/// Write out what `toks` say.
pub(super) fn written_out(toks: &[Tok], kotlin: bool) -> Written {
    let mut writer = Writer {
        kotlin,
        left: MAX_WRITTEN,
        functions: HashMap::new(),
        within: Vec::new(),
    };
    let toks = at_the_end(toks);
    writer.find_functions(&toks);
    let toks = match writer.block(&toks, 0) {
        Some(written) => writer.without_functions(written),
        None => toks,
    };
    let m = matching(&toks);
    let mut again: Vec<(usize, usize)> = Vec::new();
    for i in 0..toks.len() {
        if again.last().is_some_and(|(_, end)| i < *end) {
            continue;
        }
        again.extend(later(&toks, &m, i).filter(|(a, b)| says(toks.get(*a..*b), &SAYS[2..])));
    }
    let late = toks.len();
    let mut toks = toks;
    for (a, b) in again {
        let copy = toks.get(a..b).unwrap_or_default().to_vec();
        toks.push(end_of(copy.first()));
        toks.extend(copy);
    }
    Written { toks, late }
}

/// `toks` with what `gradle.settingsEvaluated { ... }` says put behind all the
/// rest, when it is run.
fn at_the_end(toks: &[Tok]) -> Vec<Tok> {
    let m = matching(toks);
    let mut out: Vec<Tok> = Vec::with_capacity(toks.len());
    let mut more: Vec<Tok> = Vec::new();
    let mut depth = 0usize;
    let mut i = 0;
    while let Some(t) = toks.get(i) {
        let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
        let named = |k: usize, name: &str| toks.get(k).is_some_and(|t| t.is_id(name));
        let open = i + 3;
        if depth == 0
            && t.is_id("gradle")
            && stmt_start(toks, i)
            && is(i + 1, '.')
            && named(i + 2, "settingsEvaluated")
            && let Some(close) = m.get(open).copied().filter(|c| *c != NO_MATCH)
            && let (None, from) = parameters(toks, &m, open)
            && let Some(body) = toks
                .get(from..close)
                .filter(|body| !says(Some(body), LEAVES))
        {
            more.push(end_of(Some(t)));
            more.extend_from_slice(body);
            i = close + 1;
            continue;
        }
        if t.is_p('{') {
            depth += 1;
        } else if t.is_p('}') {
            depth = depth.saturating_sub(1);
        }
        out.push(t.clone());
        i += 1;
    }
    out.extend(more);
    out
}

/// What starts at `i` and is run at a time that is not known: a function, a
/// closure that is kept, and `gradle.settingsEvaluated { ... }`.
fn later(toks: &[Tok], m: &[usize], i: usize) -> Option<(usize, usize)> {
    if !stmt_start(toks, i) && !after_a_head(toks, m, i) {
        return None;
    }
    if let Some(of) = function(toks, m, i) {
        return Some(of.all);
    }
    let of_the_build = toks.get(i)?.is_id("gradle")
        || (toks.get(i)?.is_id("settings") && toks.get(i + 2)?.is_id("gradle"));
    of_the_build.then(|| (i, logical_end(toks, m, i, false)))
}

fn says(toks: Option<&[Tok]>, words: &[&str]) -> bool {
    let word = |t: &Tok| t.kind == Kind::Ident && words.contains(&t.text.as_str());
    toks.unwrap_or_default().iter().any(word)
}

fn punct(c: char, line: u32) -> Tok {
    Tok {
        kind: Kind::Punct,
        text: c.to_string(),
        line,
        interp: false,
    }
}

/// The end of a statement.
fn end_of(at: Option<&Tok>) -> Tok {
    punct(';', at.map_or(0, |t| t.line))
}

fn text_tok(text: &str, line: u32) -> Tok {
    Tok {
        kind: Kind::Str,
        text: text.to_string(),
        line,
        interp: false,
    }
}

/// The text where nothing is to be filled in.
fn plain(t: &Tok) -> Option<&str> {
    let is = t.kind == Kind::Str && !(t.interp && t.text.contains('$'));
    is.then_some(t.text.as_str())
}

/// What stands in the brackets of a call of one of `names`, where that is all
/// of `toks`. An empty name is for brackets alone.
pub(super) fn in_call<'t>(toks: &'t [Tok], names: &[&str]) -> Option<&'t [Tok]> {
    let (name, rest) = match toks {
        [name, rest @ ..] if name.kind == Kind::Ident => (name.text.as_str(), rest),
        rest => ("", rest),
    };
    match rest {
        [open, inner @ .., close] if open.is_p('(') && close.is_p(')') => {
            names.contains(&name).then_some(inner)
        }
        _ => None,
    }
}

/// The function, or the closure that is kept, whose declaration starts at `i`.
fn function(toks: &[Tok], m: &[usize], i: usize) -> Option<Function> {
    let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    let close = |k: usize| m.get(k).copied().filter(|c| *c != NO_MATCH && *c > k);
    // `private void f(String a) {`
    const HOW: &[&str] = &[
        "private",
        "public",
        "protected",
        "static",
        "internal",
        "inline",
    ];
    let start = i;
    let how = |t: &Tok| t.kind == Kind::Ident && HOW.contains(&t.text.as_str());
    let i = i + (toks.get(i..)?.iter()).take_while(|t| how(t)).count();
    let first = toks.get(i).filter(|t| t.kind == Kind::Ident)?;
    let name = toks.get(i + 1).filter(|t| t.kind == Kind::Ident)?;
    if STATEMENTS.contains(&first.text.as_str()) || ["new", "import"].contains(&&*first.text) {
        return None;
    }
    // `def f = { a, b -> ... }`
    if is(i + 2, '=') && is(i + 3, '{') {
        let end = close(i + 3)?;
        let (params, from) = parameters(toks, m, i + 3);
        return Some(Function {
            name: name.text.clone(),
            params: match params {
                Some(names) => names.into_iter().map(|n| (n, None)).collect(),
                None => vec![("it".to_string(), None)],
            },
            all: (start, end + 1),
            body: (from, end),
        });
    }
    // `def f(a, b = "x") {`, `fun f(a: String): String {`
    if !is(i + 2, '(') {
        return None;
    }
    let end = close(i + 2)?;
    let open = (end + 1..end + 8).find(|k| is(*k, '{'))?;
    let typed = open == end + 1 || (is(end + 1, ':') && !(end + 2..open).any(|k| is(k, '=')));
    if !typed {
        return None;
    }
    let params = split_commas(toks.get(i + 3..end)?).into_iter().map(|p| {
        let eq = p.iter().position(|t| t.is_p('='));
        let (head, default) = match eq {
            Some(eq) => (p.get(..eq)?, Some(p.get(eq + 1..)?.to_vec())),
            None => (&p[..], None),
        };
        // The name comes before the type in Kotlin.
        let name = match head.iter().position(|t| t.is_p(':')) {
            Some(colon) => head.get(colon.checked_sub(1)?)?,
            None => head.last()?,
        };
        (name.kind == Kind::Ident).then(|| (name.text.clone(), default))
    });
    Some(Function {
        name: name.text.clone(),
        params: params.collect::<Option<_>>()?,
        all: (start, close(open)? + 1),
        body: (open + 1, close(open)?),
    })
}

/// The names that the closure at `open` gives what it is called with, and
/// where its statements start. `(k, v) ->` has the two of an entry.
fn parameters(toks: &[Tok], m: &[usize], open: usize) -> (Option<Vec<String>>, usize) {
    let close = m.get(open).copied().unwrap_or(NO_MATCH);
    let mut names = Vec::new();
    let mut k = open + 1;
    while let Some(t) = toks.get(k).filter(|_| k < close && k < open + 24) {
        let arrow = t.is_p('-') && toks.get(k + 1).is_some_and(|t| t.is_p('>'));
        if arrow {
            return (Some(names), k + 2);
        }
        let next = toks.get(k + 1);
        let ends = |t: &Tok| [',', ')', '-', ':'].iter().any(|c| t.is_p(*c));
        let typed = k.checked_sub(1).is_some_and(|b| toks[b].is_p(':'));
        if t.kind == Kind::Ident {
            if next.is_some_and(ends) && !typed {
                names.push(t.text.clone());
            }
        } else if ![',', '(', ')', ':', '<', '>'].iter().any(|c| t.is_p(*c)) {
            break;
        }
        k += 1;
    }
    (None, open + 1)
}

impl Writer {
    /// The statements `toks`, written out. `None`: that would be too long.
    fn block(&mut self, toks: &[Tok], depth: usize) -> Option<Vec<Tok>> {
        let mut toks = self.folded(toks);
        if depth > MAX_DEPTH {
            return Some(toks);
        }
        if let Some(known) = self.variables(&toks) {
            toks = self.folded(&known);
        }
        let m = matching(&toks);
        let mut out: Vec<Tok> = Vec::with_capacity(toks.len());
        let mut i = 0;
        while let Some(t) = toks.get(i) {
            let head = after_a_head(&toks, &m, i);
            if (stmt_start(&toks, i) || head)
                && let Some((said, end)) = self.statement(&toks, &m, i, depth)?
            {
                self.spend(said.len())?;
                // As a branch without a block it is one with a block now.
                let (open, close) = if head { ('{', '}') } else { (';', ';') };
                out.push(punct(open, t.line));
                out.extend(said);
                out.push(punct(close, t.line));
                i = end;
                continue;
            }
            // `for (p in rootProject.children) p.name = "x"` with a block.
            if head && !t.is_p('{') && loops_at(&toks, &m, i) {
                let (a, b, end) = body_at(&toks, &m, i);
                let said = self.block(toks.get(a..b)?, depth + 1)?;
                self.spend(said.len())?;
                out.push(punct('{', t.line));
                out.extend(said);
                out.push(punct('}', t.line));
                i = end;
                continue;
            }
            out.push(t.clone());
            i += 1;
        }
        Some(out)
    }

    fn spend(&mut self, more: usize) -> Option<()> {
        self.left = self.left.checked_sub(more + 1)?;
        Some(())
    }

    /// What the statement at `i` says where it is a loop over what is written
    /// out, or a branch whose condition is known, and where it ends.
    #[allow(clippy::type_complexity)]
    fn statement(
        &mut self,
        toks: &[Tok],
        m: &[usize],
        i: usize,
        depth: usize,
    ) -> Option<Option<(Vec<Tok>, usize)>> {
        let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
        let close = |k: usize| m.get(k).copied().filter(|c| *c != NO_MATCH && *c > k);
        let Some(t) = toks.get(i) else {
            return Some(None);
        };
        if t.is_id("if") {
            let Some(end) = close(i + 1) else {
                return Some(None);
            };
            let Some(holds) = toks.get(i + 2..end).and_then(holds) else {
                return Some(None);
            };
            let then = body_at(toks, m, end + 1);
            let or_else =
                (then.2..then.2 + 2).find(|k| toks.get(*k).is_some_and(|t| t.is_id("else")));
            let other = or_else.map(|k| body_at(toks, m, k + 1));
            let after = other.map_or(then.2, |other| other.2);
            let of = if holds { Some(then) } else { other };
            let said = of.and_then(|(a, b, _)| toks.get(a..b)).unwrap_or_default();
            return Some(Some((self.block(said, depth + 1)?, after)));
        }
        // `for (x in ["a", "b"]) {`
        if t.is_id("for") {
            let Some(end) = close(i + 1) else {
                return Some(None);
            };
            let head = toks.get(i + 2..end).unwrap_or_default();
            let Some(at) = head.iter().position(|t| t.is_id("in") || t.is_p(':')) else {
                return Some(None);
            };
            let (named, of) = (&head[..at], &head[at + 1..]);
            let names: Vec<String> = match named.first() {
                Some(t) if t.is_p('(') => {
                    let names = named.iter().filter(|t| t.kind == Kind::Ident);
                    names.map(|t| t.text.clone()).collect()
                }
                _ => named.last().map(|t| t.text.clone()).into_iter().collect(),
            };
            let of_m = matching(of);
            let Some((list, _)) = self.list(of, &of_m, 0).filter(|(_, end)| *end == of.len())
            else {
                return Some(None);
            };
            let (a, b, after) = body_at(toks, m, end + 1);
            let body = toks.get(a..b).unwrap_or_default();
            let said = self.each(body, &names, &list, depth)?;
            return Some(said.map(|said| (said, after)));
        }
        if let Some(said) = self.called(toks, m, i, depth)? {
            return Some(Some(said));
        }
        // `include(*["a", "b"])`
        if t.is_id("include") || t.is_id("includeFlat") {
            let said = self.include_all(toks, m, i);
            return Some(said);
        }
        // `["a", "b"].each {`
        let Some((list, end)) = self.list(toks, m, i) else {
            return Some(None);
        };
        let looped = toks.get(end + 1).is_some_and(|t| {
            ["each", "forEach", "onEach"].contains(&t.text.as_str()) && t.kind == Kind::Ident
        });
        let open = end + 2;
        // `.forEach(::include)`
        if is(end, '.') && looped && is(open, '(') {
            let handed = close(open).and_then(|end| Some((toks.get(open + 1..end)?, end + 1)));
            let of = handed.and_then(|(of, end)| match of {
                [a, b, name] if name.is_id("include") || name.is_id("includeFlat") => {
                    (a.is_p(':') && b.is_p(':')).then_some((name, end))
                }
                _ => None,
            });
            return Some(of.and_then(|(name, end)| Some((call_with(name, &list)?, end))));
        }
        if !(is(end, '.') && looped && is(open, '{')) {
            return Some(None);
        }
        let Some(last) = close(open) else {
            return Some(None);
        };
        // What is done with the list after that is no loop.
        if is(last + 1, '.') {
            return Some(None);
        }
        let (names, from) = parameters(toks, m, open);
        let names = names.unwrap_or_else(|| vec!["it".to_string()]);
        let body = toks.get(from..last).unwrap_or_default();
        let said = self.each(body, &names, &list, depth)?;
        Some(said.map(|said| (said, last + 1)))
    }

    /// `include(*["a", "b"])` and `include(["a", "b"] as String[])` with the
    /// texts alone, and where that ends.
    fn include_all(&self, toks: &[Tok], m: &[usize], i: usize) -> Option<(Vec<Tok>, usize)> {
        let next = toks.get(i + 1).filter(|t| t.is_p('['));
        // `include all`, whose list stands there now.
        let (args, end) = if next.is_some() {
            let end = logical_end(toks, m, i + 1, true);
            (vec![toks.get(i + 1..end)?.to_vec()], end)
        } else {
            call_args(toks, m, i)?
        };
        let [arg] = &args[..] else {
            return None;
        };
        let of = match &arg[..] {
            [star, rest @ ..] if star.is_p('*') => rest,
            of => of,
        };
        let (list, last) = self.list(of, &matching(of), 0)?;
        let of = (last == of.len()).then(|| call_with(toks.get(i)?, &list))?;
        Some((of?, end))
    }

    /// The statements of a loop for each of a list. `Some(None)`: they cannot
    /// be written out, and `None`: they are too many.
    fn each(
        &mut self,
        body: &[Tok],
        names: &[String],
        list: &List,
        depth: usize,
    ) -> Option<Option<Vec<Tok>>> {
        // `if (it == "x") return` goes on with the next one.
        let mut out: Vec<Tok> = Vec::new();
        for value in list {
            let mut with: HashMap<String, Value> = HashMap::new();
            match (names, value) {
                ([one], value) => {
                    with.insert(one.clone(), value.clone());
                }
                ([key, of], Value::Entry(k, v)) => {
                    with.insert(key.clone(), (**k).clone());
                    with.insert(of.clone(), (**v).clone());
                }
                _ => return Some(None),
            }
            self.spend(body.len())?;
            let Some(said) = self.replaced(body, &with, &|_| false) else {
                return Some(None);
            };
            let mut said = self.block(&said, depth + 1)?;
            if says(Some(&said), LEAVES) {
                let Some(end) = left_at(&said) else {
                    return Some(None);
                };
                said.truncate(end);
            }
            self.spend(said.len())?;
            out.extend(said);
            out.push(end_of(body.last()));
        }
        Some(Some(out))
    }

    /// The list or the map that is written out from `i` on, with what is done
    /// to it before a loop, and where it ends.
    fn list(&self, toks: &[Tok], m: &[usize], i: usize) -> Option<(List, usize)> {
        // Calls that leave the list as it is, but for its order.
        const SAME: &[&str] = &[
            "toList",
            "toSet",
            "asList",
            "sort",
            "sorted",
            "unique",
            "distinct",
            "reversed",
            "toTypedArray",
            "toArray",
            "asSequence",
        ];
        let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
        let close = |k: usize| m.get(k).copied().filter(|c| *c != NO_MATCH && *c > k);
        let (mut list, mut end) = self.first_list(toks, m, i)?;
        for _ in 0..MAX_DEPTH {
            // `["a"] as String[]`
            if toks.get(end).is_some_and(|t| t.is_id("as")) {
                end += 2;
                if is(end, '[') {
                    end += 2;
                }
                continue;
            }
            // `["a"] + ["b"]`
            if is(end, '+')
                && let Some((more, last)) = self.first_list(toks, m, end + 1)
            {
                list.extend(more);
                end = last;
                continue;
            }
            let Some(call) = toks.get(end + 1).filter(|_| is(end, '.')) else {
                break;
            };
            let open = end + 2;
            let Some(last) = close(open) else {
                break;
            };
            if SAME.contains(&call.text.as_str()) {
                end = last + 1;
                continue;
            }
            let maps = call.is_id("collect") || call.is_id("map");
            let filters = call.is_id("findAll") || call.is_id("filter");
            if !is(open, '{') || !(maps || filters) {
                break;
            }
            let (names, from) = parameters(toks, m, open);
            let names = names.unwrap_or_else(|| vec!["it".to_string()]);
            let ([name], Some(body)) = (&names[..], toks.get(from..last)) else {
                break;
            };
            let mut out = List::new();
            let mut known = true;
            for value in std::mem::take(&mut list) {
                let with = HashMap::from([(name.clone(), value.clone())]);
                let said = self.replaced(body, &with, &|_| false);
                let said = said.map(|toks| self.folded(&toks)).unwrap_or_default();
                if maps {
                    out.push(match &said[..] {
                        [one] => plain(one).map_or(Value::Unread, |t| Value::Text(t.to_string())),
                        _ => Value::Unread,
                    });
                } else if holds(&said) != Some(false) {
                    known &= holds(&said).is_some();
                    out.push(value);
                }
            }
            // Which ones are left is not known.
            if !known {
                return None;
            }
            list = out;
            end = last + 1;
        }
        Some((list, end))
    }

    /// The list or the map that is written out from `i` on.
    fn first_list(&self, toks: &[Tok], m: &[usize], i: usize) -> Option<(List, usize)> {
        let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
        let close = |k: usize| m.get(k).copied().filter(|c| *c != NO_MATCH && *c > k);
        const LISTS: &[&str] = &[
            "listOf",
            "setOf",
            "arrayOf",
            "mapOf",
            "mutableListOf",
            "linkedSetOf",
            "linkedMapOf",
            "sequenceOf",
        ];
        let t = toks.get(i)?;
        // `"a,b".split(",")`
        if let Some(text) = plain(t) {
            let call = toks.get(i + 2)?;
            if is(i + 1, '.') && call.is_id("tokenize") && is(i + 3, '(') && is(i + 4, ')') {
                let parts = text.split_whitespace().map(|p| Value::Text(p.to_string()));
                return Some((parts.collect(), i + 5));
            }
            let by = plain(toks.get(i + 4)?)?;
            let is_split =
                is(i + 1, '.') && call.is_id("split") && is(i + 3, '(') && is(i + 5, ')');
            // In Groovy it is a pattern.
            let one = by.chars().count() == 1 && !"|.*+?^$\\()[]{}".contains(by);
            if !is_split || !one {
                return None;
            }
            let parts = text.split(by).map(|p| Value::Text(p.to_string()));
            return Some((parts.collect(), i + 6));
        }
        // `1..3`
        if t.kind == Kind::Num {
            let (range, end) = match (is(i + 1, '.') && is(i + 2, '.'), toks.get(i + 3)) {
                (true, Some(last)) => (format!("{}..{}", t.text, last.text), i + 4),
                _ => (t.text.clone(), i + 1),
            };
            let (first, last) = range.split_once("..")?;
            let (first, last): (u32, u32) = (first.parse().ok()?, last.parse().ok()?);
            let all = (last.checked_sub(first)? < 1000).then_some(first..=last)?;
            return Some((all.map(|n| Value::Text(n.to_string())).collect(), end));
        }
        let open = if t.is_p('[') {
            i
        } else if LISTS.contains(&t.text.as_str()) {
            i + 1
        } else if t.is_p('(') && !toks.get(i + 1)?.is_p('(') {
            // `(["a", "b"])`, `(1..3)`
            let (list, end) = self.list(toks, m, i + 1)?;
            return (Some(end) == close(i)).then_some((list, end + 1));
        } else {
            return None;
        };
        let end = close(open)?;
        let inner = toks.get(open + 1..end)?;
        let one = |t: &[Tok]| match t {
            [t] => plain(t).map_or(Value::Unread, |text| Value::Text(text.to_string())),
            _ => Value::Unread,
        };
        let each = split_commas(inner).into_iter().map(|e| {
            let at = e.iter().position(|t| t.is_p(':') || t.is_id("to"));
            match at {
                Some(at) if at > 0 => {
                    let key = match &e[..at] {
                        // `[a: "x"]`
                        [k] if k.kind == Kind::Ident && e[at].is_p(':') => {
                            Value::Text(k.text.clone())
                        }
                        key => one(key),
                    };
                    Value::Entry(Box::new(key), Box::new(one(&e[at + 1..])))
                }
                _ => one(&e),
            }
        });
        let list: List = each.filter(|v| !matches!(v, Value::Entry(k, _) if matches!(**k, Value::Text(ref t) if t.is_empty()))).collect();
        // `[:]` is empty.
        let none = matches!(inner, [colon] if colon.is_p(':'));
        Some((if none { List::new() } else { list }, end + 1))
    }

    /// `body` with each name of `with` replaced by its value. `None`: one of
    /// them is given another value there.
    /// Where `stay` says so it stands for itself.
    fn replaced(
        &self,
        body: &[Tok],
        with: &HashMap<String, Value>,
        stay: &dyn Fn(usize) -> bool,
    ) -> Option<Vec<Tok>> {
        let m = matching(body);
        let is = |k: usize, c: char| body.get(k).is_some_and(|t| t.is_p(c));
        // Closures that have names of their own.
        let mut own: Vec<(usize, Vec<String>)> = Vec::new();
        let mut out: Vec<Tok> = Vec::with_capacity(body.len());
        let mut skip = 0;
        for (i, t) in body.iter().enumerate() {
            while own.last().is_some_and(|(end, _)| i >= *end) {
                own.pop();
            }
            if own.len() > MAX_OWN {
                return None;
            }
            if t.is_p('{') {
                let (names, _) = parameters(body, &m, i);
                let end = m.get(i).copied().unwrap_or(NO_MATCH);
                let callee = callee(body, &m, i);
                // What has the names of the block around it.
                let clear = callee.is_none_or(|c| {
                    STATEMENTS.contains(&c)
                        || (self.kotlin && ["apply", "run", "with"].contains(&c))
                });
                match names {
                    Some(names) => own.push((end, names)),
                    None if !clear => own.push((end, vec!["it".to_string()])),
                    None => {}
                }
            }
            if i < skip {
                continue;
            }
            let hidden = |name: &str| own.iter().any(|(_, names)| names.iter().any(|n| n == name));
            if t.kind == Kind::Str {
                let mut t = t.clone();
                if t.interp {
                    t.text = self.filled(&t.text, with, &hidden);
                }
                out.push(t);
                continue;
            }
            let value = (t.kind == Kind::Ident && !hidden(&t.text))
                .then(|| with.get(&t.text))
                .flatten();
            let member = i.checked_sub(1).is_some_and(|k| is(k, '.'));
            let Some(value) = value.filter(|_| !member && !stay(i)) else {
                out.push(t.clone());
                continue;
            };
            let listed = i
                .checked_sub(1)
                .is_some_and(|k| is(k, '(') || is(k, ',') || is(k, '['));
            let assigned = is(i + 1, '=') && !is(i + 2, '=') && !is(i + 2, '~');
            if listed && ((is(i + 1, ':') && !self.kotlin) || (assigned && self.kotlin)) {
                // The name of an argument.
                out.push(t.clone());
                continue;
            }
            let declared = i.checked_sub(1).and_then(|k| body.get(k)).is_some_and(|p| {
                p.line == t.line && DECLARES.contains(&p.text.as_str()) && p.kind == Kind::Ident
            });
            let changed = ["+", "-", "<"].iter().any(|c| {
                let c = c.chars().next().unwrap_or(' ');
                is(i + 1, c) && (is(i + 2, '=') || (c == '<' && is(i + 2, c)))
            });
            if assigned || declared || changed {
                return None;
            }
            // In a closure that has another thing of that name.
            if let Value::Expr(of) = value
                && of.iter().any(|t| t.kind == Kind::Ident && hidden(&t.text))
            {
                return None;
            }
            // `it.key`, `e.value`
            let part = body
                .get(i + 2)
                .filter(|_| is(i + 1, '.') && !is(i + 3, '('));
            let (value, more) = match (value, part) {
                (Value::Entry(k, _), Some(p)) if p.is_id("key") => (&**k, 2),
                (Value::Entry(_, v), Some(p)) if p.is_id("value") => (&**v, 2),
                (value, _) => (value, 0),
            };
            skip = i + 1 + more;
            out.extend(put(value, t.line));
        }
        Some(out)
    }

    /// The text `of` with the values of `with` filled in.
    fn filled(
        &self,
        of: &str,
        with: &HashMap<String, Value>,
        hidden: &dyn Fn(&str) -> bool,
    ) -> String {
        let known = |name: &str| with.get(name).filter(|_| !hidden(name));
        let mut out = String::new();
        let mut rest = of;
        while let Some((before, after)) = rest.split_once('$') {
            out.push_str(before);
            let Some((expr, more)) = value_at(after, self.kotlin) else {
                out.push('$');
                rest = after;
                continue;
            };
            let toks = lex(expr, self.kotlin, 4);
            rest = more;
            let named = |t: &Tok| t.kind == Kind::Ident && known(&t.text).is_some();
            if !toks.iter().any(named) {
                out.push_str("${");
                out.push_str(expr);
                out.push('}');
                continue;
            }
            let with: HashMap<String, Value> = (with.iter())
                .filter(|(name, _)| !hidden(name))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect();
            let said = self
                .replaced(&toks, &with, &|_| false)
                .map(|toks| self.folded(&toks));
            match said.as_deref() {
                Some([one]) if plain(one).is_some() => out.push_str(&one.text),
                Some(toks) => match written(toks) {
                    Some(text) => out.push_str(&format!("${{{text}}}")),
                    None => out.push_str(&format!("${{{UNREAD}}}")),
                },
                None => out.push_str(&format!("${{{UNREAD}}}")),
            }
        }
        out.push_str(rest);
        out
    }

    /// `toks` with what is known of texts worked out: `"a" + "b"`,
    /// `"a-b".replace("-", "/")`.
    fn folded(&self, toks: &[Tok]) -> Vec<Tok> {
        let mut out: Vec<Tok> = Vec::with_capacity(toks.len());
        let mut i = 0;
        while let Some(t) = toks.get(i) {
            out.push(t.clone());
            i += 1;
            if t.kind != Kind::Str {
                continue;
            }
            // `"${"a"}"` comes of what was filled in.
            if t.interp
                && let Some(last) = out.last_mut()
            {
                last.text = self.filled(&t.text, &HashMap::new(), &|_| false);
            }
            while let Some(text) = out.last().and_then(plain).map(str::to_string) {
                let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
                let arg = |k: usize| toks.get(k).and_then(plain);
                let mut done = None;
                if is(i, '.') && is(i + 2, '(') {
                    let call = toks.get(i + 1).map_or("", |t| t.text.as_str());
                    if is(i + 3, ')') {
                        let same = match call {
                            "toString" => Some(text.clone()),
                            "toLowerCase" | "lowercase" => Some(text.to_lowercase()),
                            "toUpperCase" | "uppercase" => Some(text.to_uppercase()),
                            "trim" => Some(text.trim().to_string()),
                            _ => None,
                        };
                        done = same.map(|text| (text, i + 4));
                    } else if is(i + 4, ')')
                        && let Some(what) = arg(i + 3)
                    {
                        let cut = match call {
                            "removePrefix" => text.strip_prefix(what),
                            "removeSuffix" => text.strip_suffix(what),
                            "substringAfterLast" => text.rsplit_once(what).map(|(_, b)| b),
                            "substringBeforeLast" => text.rsplit_once(what).map(|(a, _)| a),
                            _ => None,
                        };
                        let known = call.starts_with("remove") || call.starts_with("substring");
                        let cut = known.then(|| cut.unwrap_or(&text).to_string());
                        done = cut.map(|text| (text, i + 5));
                    } else if call == "replace"
                        && is(i + 4, ',')
                        && is(i + 6, ')')
                        && let (Some(what), Some(by)) = (arg(i + 3), arg(i + 5))
                    {
                        done = Some((text.replace(what, by), i + 7));
                    }
                } else if is(i, '+')
                    && let Some(more) = arg(i + 1)
                    && !['.', '['].iter().any(|c| is(i + 2, *c))
                {
                    // Not behind another operator, or a call without brackets.
                    let before = out.len().checked_sub(2).and_then(|k| out.get(k));
                    let starts = before.is_none_or(|b| {
                        ['(', '=', ',', '[', '{', ':', ';']
                            .iter()
                            .any(|c| b.is_p(*c))
                            || b.kind == Kind::Ident
                    });
                    done = starts.then(|| (format!("{text}{more}"), i + 2));
                }
                let Some((text, next)) = done else {
                    break;
                };
                if let Some(last) = out.last_mut() {
                    *last = text_tok(&text, last.line);
                }
                i = next;
            }
        }
        out
    }

    /// `toks` with each variable that is given a text or a list once, and that
    /// nothing changes, replaced by it.
    fn variables(&self, toks: &[Tok]) -> Option<Vec<Tok>> {
        let m = matching(toks);
        let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
        // Name -> where it is declared and where its value starts.
        let mut found: HashMap<&str, (usize, usize)> = HashMap::new();
        let mut not: HashSet<&str> = HashSet::new();
        let mut with: HashMap<String, Value> = HashMap::new();
        for (i, pair) in toks.windows(2).enumerate() {
            let [before, t] = pair else {
                continue;
            };
            let word = before.kind == Kind::Ident && DECLARES.contains(&before.text.as_str());
            // `List<String> names = `, `String[] names = `
            let typed = before.is_p('>') || before.is_p(']');
            if t.kind != Kind::Ident || before.line != t.line || !(word || typed) {
                continue;
            }
            let at = i + 1;
            // `val names: List<String> = `
            let mut eq = at + 1;
            if is(eq, ':') {
                eq = (eq..eq + 8).find(|k| is(*k, '=')).unwrap_or(eq);
            }
            if found.insert(&t.text, (at, eq + 1)).is_some() || !is(eq, '=') {
                not.insert(&t.text);
                continue;
            }
            let end = logical_end(toks, &m, eq + 1, false);
            let value = toks.get(eq + 1..end).unwrap_or_default();
            let known = match value {
                [one] if plain(one).is_some() => Value::Text(one.text.clone()),
                value if is_project(value) => Value::Expr(value.to_vec()),
                value => {
                    let whole = self.list(value, &matching(value), 0);
                    if whole.is_none_or(|(_, end)| end != value.len()) {
                        continue;
                    }
                    Value::Expr(value.to_vec())
                }
            };
            with.insert(t.text.clone(), known);
        }
        if with.is_empty() {
            return None;
        }
        for (i, t) in toks.iter().enumerate() {
            let of = found.get(t.text.as_str()).filter(|_| t.kind == Kind::Ident);
            if of.is_none_or(|(at, _)| *at == i) {
                continue;
            }
            let before = i.checked_sub(1).and_then(|k| toks.get(k));
            if before.is_some_and(|t| t.is_p('.')) {
                continue;
            }
            let of_a_kind = match with.get(&t.text) {
                Some(Value::Expr(of)) if is_project(of) => {
                    // Under its new name it has another path.
                    let gets = |name: &str| toks.get(i + 2).is_some_and(|t| t.is_id(name));
                    let renamed =
                        is(i + 1, '.') && (gets("name") && is(i + 3, '=') || gets("setName"));
                    let more = toks.get(i + 1..).unwrap_or_default();
                    !(renamed
                        && more
                            .iter()
                            .any(|n| n.kind == Kind::Ident && n.text == t.text))
                }
                // A list can be changed by what it is handed to.
                Some(Value::Expr(_)) => is_only_read(toks, i),
                _ => true,
            };
            // One that is given another value.
            let assigned = is(i + 1, '=') && !is(i + 2, '=') && !is(i + 2, '~');
            let changed = (is(i + 1, '+') || is(i + 1, '-')) && (is(i + 2, '=') || is(i + 2, '+'));
            if assigned || changed || !of_a_kind {
                not.insert(&t.text);
            }
        }
        with.retain(|name, _| !not.contains(name.as_str()));
        let stay = |i: usize| {
            let t = toks.get(i).map_or("", |t| t.text.as_str());
            found.get(t).is_some_and(|(at, _)| *at == i)
        };
        (!with.is_empty())
            .then(|| self.replaced(toks, &with, &stay))
            .flatten()
    }

    /// Find the functions that say something of projects.
    fn find_functions(&mut self, toks: &[Tok]) {
        let m = matching(toks);
        let mut twice: HashSet<String> = HashSet::new();
        let mut i = 0;
        while i < toks.len() {
            let Some(of) = function(toks, &m, i) else {
                i += 1;
                continue;
            };
            // One in another one is not called from outside of it.
            i = of.all.1;
            let body = toks.get(of.body.0..of.body.1).unwrap_or_default().to_vec();
            let name = of.name.clone();
            if self.functions.insert(name.clone(), (of, body)).is_some() {
                twice.insert(name);
            }
        }
        // Those that are left early, and that say nothing of projects or call
        // one that may, stay as they are.
        let names: HashSet<String> = self.functions.keys().cloned().collect();
        self.functions.retain(|name, (_, body)| {
            let calls = |t: &Tok| t.kind == Kind::Ident && names.contains(&t.text);
            let follows = says(Some(body), SAYS) || body.iter().any(calls);
            follows && !twice.contains(name) && !says(Some(body), LEAVES)
        });
    }

    /// What the call of one of them at `i` says, and where it ends.
    #[allow(clippy::type_complexity)]
    fn called(
        &mut self,
        toks: &[Tok],
        m: &[usize],
        i: usize,
        depth: usize,
    ) -> Option<Option<(Vec<Tok>, usize)>> {
        let name = toks.get(i).filter(|t| t.kind == Kind::Ident);
        let name = name.map_or("", |t| t.text.as_str());
        let Some((of, body)) = self.functions.get(name) else {
            return Some(None);
        };
        if self.within.iter().any(|w| w == name) {
            return Some(None);
        }
        let Some((said, end)) = self.call(toks, m, i, of, body) else {
            return Some(None);
        };
        self.within.push(name.to_string());
        let said = self.block(&said, depth + 1);
        self.within.pop();
        Some(Some((said?, end)))
    }

    /// `toks` without the functions that nothing in it calls any more.
    fn without_functions(&self, toks: Vec<Tok>) -> Vec<Tok> {
        if self.functions.is_empty() {
            return toks;
        }
        let m = matching(&toks);
        let found = (0..toks.len()).filter(|i| stmt_start(&toks, *i));
        let found: Vec<Function> = found
            .filter_map(|i| function(&toks, &m, i))
            .filter(|of| self.functions.contains_key(&of.name))
            .collect();
        // How often each word is said, and those in texts.
        let mut said: HashMap<&str, usize> = HashMap::new();
        for t in &toks {
            if t.kind == Kind::Ident {
                *said.entry(&t.text).or_default() += 1;
            } else if t.interp && t.text.contains('$') {
                let words = t.text.split(|c: char| !c.is_alphanumeric() && c != '_');
                words.for_each(|word| *said.entry(word).or_default() += 1);
            }
        }
        // Where it is named, but for its own declaration.
        let named = |of: &&Function| said.get(of.name.as_str()).is_some_and(|n| *n > 1);
        let gone: HashMap<usize, usize> = (found.iter())
            .filter(|of| !named(of))
            .map(|of| of.all)
            .collect();
        let mut out: Vec<Tok> = Vec::with_capacity(toks.len());
        let mut i = 0;
        while let Some(t) = toks.get(i) {
            if let Some(end) = gone.get(&i) {
                out.push(end_of(Some(t)));
                i = *end;
            } else {
                out.push(t.clone());
                i += 1;
            }
        }
        out
    }

    /// What the call at `i` of the function `of` says, and where it ends.
    fn call(
        &self,
        toks: &[Tok],
        m: &[usize],
        i: usize,
        of: &Function,
        body: &[Tok],
    ) -> Option<(Vec<Tok>, usize)> {
        let none = || {
            let close = m.get(i + 1).copied().filter(|c| *c == i + 2)?;
            Some((Vec::new(), close + 1))
        };
        let (args, end) = call_args(toks, m, i).or_else(none)?;
        if args.len() > of.params.len() {
            return None;
        }
        let mut with: HashMap<String, Value> = HashMap::new();
        for (k, (name, default)) in of.params.iter().enumerate() {
            let named = args.iter().find(
                |a| matches!(&a[..], [n, eq, ..] if self.kotlin && n.is_id(name) && eq.is_p('=')),
            );
            let is_named = |a: &Vec<Tok>| {
                self.kotlin && a.len() > 2 && a[0].kind == Kind::Ident && a[1].is_p('=')
            };
            let arg = match named {
                Some(arg) => arg.get(2..),
                None => args.get(k).filter(|a| !is_named(a)).map(Vec::as_slice),
            };
            let value = value_of(arg.or(default.as_deref())?);
            with.insert(name.clone(), value);
        }
        Some((self.replaced(body, &with, &|_| false)?, end))
    }
}

/// Where a `return` or a `continue` that is surely run ends the statements of
/// a loop. `None`: something else leaves them, or it may not be run.
fn left_at(toks: &[Tok]) -> Option<usize> {
    let mut depth = 0usize;
    for (i, t) in toks.iter().enumerate() {
        if t.is_p('{') {
            depth += 1;
        } else if t.is_p('}') {
            depth = depth.saturating_sub(1);
        } else if t.kind == Kind::Ident && LEAVES.contains(&t.text.as_str()) {
            let next = toks.get(i + 1);
            let alone = next.is_none_or(|n| n.is_p(';') || n.is_p('}') || n.line > t.line);
            let known = t.is_id("return") || t.is_id("continue");
            return (depth == 0 && alone && known && stmt_start(toks, i)).then_some(i);
        }
    }
    None
}

/// `name("a", "b")` with the texts of a list. `None`: one of them is not known.
fn call_with(name: &Tok, list: &List) -> Option<Vec<Tok>> {
    let line = name.line;
    let mut out = vec![name.clone(), punct('(', line)];
    for value in list {
        let Value::Text(text) = value else {
            return None;
        };
        out.extend([text_tok(text, line), punct(',', line)]);
    }
    out.push(punct(')', line));
    Some(out)
}

/// Whether the statement at `i` is the branch of a condition, without a block:
/// `if (x) include("a")`.
pub(super) fn after_a_head(toks: &[Tok], m: &[usize], i: usize) -> bool {
    let Some(before) = i.checked_sub(1) else {
        return false;
    };
    let Some(t) = toks.get(before) else {
        return false;
    };
    if t.is_id("else") {
        return true;
    }
    let open = m
        .get(before)
        .copied()
        .filter(|o| t.is_p(')') && *o != NO_MATCH);
    let callee = open.and_then(|o| toks.get(o.checked_sub(1)?));
    callee.is_some_and(|t| t.is_id("if") || t.is_id("for") || t.is_id("while"))
}

/// Whether the statement at `i` is all that a `for` before it goes over.
fn loops_at(toks: &[Tok], m: &[usize], i: usize) -> bool {
    let open = i.checked_sub(1).and_then(|k| m.get(k).copied());
    let head = open.filter(|o| *o != NO_MATCH && *o < i);
    let callee = head.and_then(|o| toks.get(o.checked_sub(1)?));
    callee.is_some_and(|t| t.is_id("for"))
}

/// The name of what the block at `open` is called on.
fn callee<'t>(toks: &'t [Tok], m: &[usize], open: usize) -> Option<&'t str> {
    let last = open.checked_sub(1)?;
    let name = if toks.get(last)?.is_p(')') {
        let start = m.get(last).copied().filter(|o| *o < last)?;
        start.checked_sub(1)?
    } else {
        last
    };
    let t = toks.get(name).filter(|t| t.kind == Kind::Ident)?;
    Some(&t.text)
}

/// The block or the statement at `i`: where what is in it starts and ends, and
/// where it ends itself.
fn body_at(toks: &[Tok], m: &[usize], i: usize) -> (usize, usize, usize) {
    let block = toks.get(i).is_some_and(|t| t.is_p('{'));
    match m.get(i).copied().filter(|c| block && *c != NO_MATCH) {
        Some(close) => (i + 1, close, close + 1),
        None if i < toks.len() => {
            let end = logical_end(toks, m, i, false);
            (i, end, end)
        }
        None => (i, i, i),
    }
}

/// Whether a condition holds that asks for texts which are known.
fn holds(cond: &[Tok]) -> Option<bool> {
    let text = |t: &Tok| plain(t).map(str::to_string);
    match cond {
        [one] if one.is_id("true") => Some(true),
        [one] if one.is_id("false") => Some(false),
        [not, rest @ ..] if not.is_p('!') => {
            // What stands behind it without brackets is only the first part.
            let whole = in_call(rest, &[""]);
            let one = Some(rest).filter(|rest| rest.len() == 1);
            holds(whole.or(one)?).map(|h| !h)
        }
        [a, eq, is, b] if is.is_p('=') && (eq.is_p('=') || eq.is_p('!')) => {
            Some((text(a)? == text(b)?) == eq.is_p('='))
        }
        [a, dot, call, _, b, _] if dot.is_p('.') => {
            let (a, b) = (text(a)?, text(b)?);
            match call.text.as_str() {
                "startsWith" => Some(a.starts_with(&b)),
                "endsWith" => Some(a.ends_with(&b)),
                "contains" => Some(a.contains(&b)),
                "equals" => Some(a == b),
                _ => None,
            }
        }
        _ => None,
    }
}

/// An argument of a call as the value of a parameter.
fn value_of(arg: &[Tok]) -> Value {
    if let [one] = arg
        && let Some(text) = plain(one)
    {
        return Value::Text(text.to_string());
    }
    // What a closure around the call has a name for stays that.
    let named = matches!(arg, [one] if one.kind == Kind::Ident && one.text != "null");
    if named || is_project(arg) {
        return Value::Expr(arg.to_vec());
    }
    Value::Unread
}

/// Whether an expression is `project(":a")` or `rootProject`.
fn is_project(of: &[Tok]) -> bool {
    match of {
        [settings, _, rest @ ..] if settings.is_id("settings") => is_project(rest),
        [one] => one.is_id("rootProject"),
        of => in_call(of, &["project", "findProject"]).is_some(),
    }
}

/// Whether the list that the name at `i` stands for is only gone through, or
/// included.
fn is_only_read(toks: &[Tok], i: usize) -> bool {
    const READS: &[&str] = &[
        "each",
        "forEach",
        "collect",
        "map",
        "findAll",
        "filter",
        "toList",
        "toSet",
        "sorted",
        "toTypedArray",
        "toArray",
    ];
    let is = |k: usize, c: char| toks.get(k).is_some_and(|t| t.is_p(c));
    if is(i + 1, '.') {
        return toks
            .get(i + 2)
            .is_some_and(|t| READS.contains(&t.text.as_str()));
    }
    let mut before = toks.get(..i).unwrap_or_default();
    if before.last().is_some_and(|t| t.is_id("in") || t.is_p(':')) {
        return true;
    }
    while let [rest @ .., last] = before
        && (last.is_p('(') || last.is_p('*'))
    {
        before = rest;
    }
    let call = before.last();
    call.is_some_and(|t| t.is_id("include") || t.is_id("includeFlat"))
}

/// The tokens that say `value`.
fn put(value: &Value, line: u32) -> Vec<Tok> {
    let unread = || {
        vec![Tok {
            kind: Kind::Ident,
            text: UNREAD.to_string(),
            line,
            interp: false,
        }]
    };
    match value {
        Value::Text(text) => vec![text_tok(text, line)],
        Value::Expr(toks) => {
            let on_line = |t: &Tok| Tok { line, ..t.clone() };
            toks.iter().map(on_line).collect()
        }
        Value::Entry(..) | Value::Unread => unread(),
    }
}

/// `toks` as they are written in a text: `${project(":a").name}`. `None`: that
/// cannot be told apart from the end of it.
fn written(toks: &[Tok]) -> Option<String> {
    let mut out = String::new();
    for t in toks {
        if t.kind == Kind::Str {
            let text = plain(t).filter(|t| !t.contains(['"', '\'', '{', '}', '\\']))?;
            out.push_str(&format!("'{text}'"));
        } else if t.is_p('{') || t.is_p('}') || t.text == UNREAD {
            return None;
        } else {
            out.push_str(&t.text);
        }
    }
    Some(out)
}

/// The expression behind a `$` in a text, and what follows it. `None`: there is
/// none.
pub(super) fn value_at(after: &str, kotlin: bool) -> Option<(&str, &str)> {
    if let Some(inner) = after.strip_prefix('{') {
        let mut depth = 0usize;
        for (i, c) in inner.char_indices() {
            match c {
                '{' => depth += 1,
                '}' if depth == 0 => return Some((inner.get(..i)?, inner.get(i + 1..)?)),
                '}' => depth -= 1,
                _ => {}
            }
        }
        return None;
    }
    let word = |c: char| c.is_alphanumeric() || c == '_' || UNREAD.starts_with(c);
    let mut end = after.find(|c| !word(c)).unwrap_or(after.len());
    // `$a.b` is one value in Groovy. The lexer has told the dot of Kotlin's
    // apart.
    if end == 0 {
        return None;
    }
    while !kotlin
        && let Some(more) = after.get(end..).and_then(|t| t.strip_prefix('.'))
        && more.starts_with(|c: char| c.is_alphabetic() || c == '_')
    {
        end = after.len() - more.len() + more.find(|c| !word(c)).unwrap_or(more.len());
    }
    Some(after.split_at(end))
}
