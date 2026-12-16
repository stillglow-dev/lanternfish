//! A minimal Cox-style query planner over [`regex_syntax::hir::Hir`]
//! (strategy P1 S1, after Russ Cox, "Regular Expression Matching with a
//! Trigram Index").
//!
//! [`plan`] turns the HIR of a query's effective regex into a boolean
//! [`GramQuery`] over folded trigrams with the **soundness** property:
//!
//! > if any line of a document matches the regex, the document's folded gram
//! > set satisfies the plan.
//!
//! The analysis tracks, per sub-expression, either an *exact* set of folded
//! strings it can match, or a set of possible prefixes and suffixes plus a
//! required gram query. Whenever information would exceed a size cap, it is
//! weakened (never strengthened), which keeps the plan sound. A plan of
//! [`GramQuery::All`] means "no usable grams": the caller full-scans (C7).
//!
//! Folding uses [`crate::fold`], the same function the index uses. Look-around
//! assertions (`^`, `$`, `\A`, `\z`, `\b`, `\B`) consume no bytes and plan as
//! the empty string.

use std::collections::BTreeSet;

use regex_syntax::hir::{Class, Hir, HirKind};

use crate::fold::{fold, fold_byte};
use crate::scheme::{GramKey, GramScheme, TrigramScheme};

/// Largest exact-string set kept before converting to prefix/suffix form.
const MAX_EXACT: usize = 64;
/// Largest class (after folding) expanded into exact strings.
const MAX_CLASS: usize = 16;
/// Largest prefix or suffix set kept.
const MAX_AFFIX: usize = 64;
/// Largest suffix x prefix product turned into cross-boundary grams.
const MAX_CROSS: usize = 1024;
/// Bytes of prefix/suffix kept. Two bytes are enough: a trigram crossing a
/// concatenation boundary takes at most two bytes from each side, and the
/// grams inside a trimmed string are moved into the query first.
///
/// For a scheme with grams longer than three bytes this is still sound (it
/// only weakens: the joined affixes are a substring of every match), but it
/// limits boundary grams to four bytes. TODO(P2.1): make it a scheme hint
/// (up to `max_gram_len - 1`) once the cross-product cost is measured.
const AFFIX_LEN: usize = 2;

/// A boolean query over gram keys: folded trigram keys (`u32`, the
/// default) or another [`GramScheme`]'s keys.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum GramQuery<K = u32> {
    /// Matches every document (no constraint).
    All,
    /// The document must contain this gram.
    Gram(K),
    /// All of these must hold (never empty, no `All` children).
    And(Vec<GramQuery<K>>),
    /// Any of these must hold (at least two, no `All` children).
    Or(Vec<GramQuery<K>>),
}

impl<K: GramKey> GramQuery<K> {
    /// Conjunction, simplified.
    pub fn and(parts: impl IntoIterator<Item = GramQuery<K>>) -> GramQuery<K> {
        let mut set = BTreeSet::new();
        for p in parts {
            match p {
                GramQuery::All => {}
                GramQuery::And(xs) => set.extend(xs),
                other => {
                    set.insert(other);
                }
            }
        }
        match set.len() {
            0 => GramQuery::All,
            1 => set.into_iter().next().unwrap_or(GramQuery::All),
            _ => GramQuery::And(set.into_iter().collect()),
        }
    }

    /// Disjunction, simplified. Any `All` branch makes the whole `All`.
    pub fn or(parts: impl IntoIterator<Item = GramQuery<K>>) -> GramQuery<K> {
        let mut set = BTreeSet::new();
        for p in parts {
            match p {
                GramQuery::All => return GramQuery::All,
                GramQuery::Or(xs) => set.extend(xs),
                other => {
                    set.insert(other);
                }
            }
        }
        match set.len() {
            // An empty disjunction would be "match nothing"; the planner never
            // builds one (every set it disjoins is non-empty). Be safe.
            0 => GramQuery::All,
            1 => set.into_iter().next().unwrap_or(GramQuery::All),
            _ => GramQuery::Or(set.into_iter().collect()),
        }
    }

    /// The conjunction of a scheme's covering grams of a folded string
    /// (`All` if it is shorter than the scheme's minimum gram).
    pub fn of_covering<S: GramScheme<Key = K>>(scheme: &S, s: &[u8]) -> GramQuery<K> {
        let mut keys = Vec::new();
        scheme.covering(s, &mut keys);
        GramQuery::and(keys.into_iter().map(GramQuery::Gram))
    }

    /// Evaluate against a membership predicate (used by tests).
    pub fn eval(&self, has: &impl Fn(K) -> bool) -> bool {
        match self {
            GramQuery::All => true,
            GramQuery::Gram(g) => has(*g),
            GramQuery::And(xs) => xs.iter().all(|x| x.eval(has)),
            GramQuery::Or(xs) => xs.iter().any(|x| x.eval(has)),
        }
    }

    /// Number of gram leaves.
    pub fn gram_count(&self) -> usize {
        match self {
            GramQuery::All => 0,
            GramQuery::Gram(_) => 1,
            GramQuery::And(xs) | GramQuery::Or(xs) => xs.iter().map(Self::gram_count).sum(),
        }
    }
}

impl GramQuery<u32> {
    /// The conjunction of all trigrams of a folded string (`All` if shorter
    /// than three bytes).
    pub fn of_folded_string(s: &[u8]) -> GramQuery<u32> {
        GramQuery::of_covering(&TrigramScheme, s)
    }
}

type StrSet = BTreeSet<Vec<u8>>;

/// Analysis of one sub-expression.
#[derive(Debug, Clone)]
struct Info<K> {
    /// If `Some`, every match is (after folding) one of these strings.
    exact: Option<StrSet>,
    /// Every match starts with one of these (folded) strings. `""` = unknown.
    prefix: StrSet,
    /// Every match ends with one of these (folded) strings.
    suffix: StrSet,
    /// Every document containing a match satisfies this.
    q: GramQuery<K>,
}

fn one(s: Vec<u8>) -> StrSet {
    std::iter::once(s).collect()
}

fn trim_prefix(s: &[u8]) -> Vec<u8> {
    s[..s.len().min(AFFIX_LEN)].to_vec()
}

fn trim_suffix(s: &[u8]) -> Vec<u8> {
    s[s.len() - s.len().min(AFFIX_LEN)..].to_vec()
}

fn exact_query<S: GramScheme>(sc: &S, set: &StrSet) -> GramQuery<S::Key> {
    GramQuery::or(set.iter().map(|s| GramQuery::of_covering(sc, s)))
}

/// Cap an affix set: first shorten every string to one byte, then give up.
fn cap_affix(set: StrSet, keep_front: bool) -> StrSet {
    if set.len() <= MAX_AFFIX {
        return set;
    }
    let shorter: StrSet = set
        .iter()
        .map(|s| {
            if keep_front {
                s[..s.len().min(1)].to_vec()
            } else {
                s[s.len() - s.len().min(1)..].to_vec()
            }
        })
        .collect();
    if shorter.len() <= MAX_AFFIX {
        shorter
    } else {
        one(Vec::new())
    }
}

impl<K: GramKey> Info<K> {
    fn exact<S: GramScheme<Key = K>>(sc: &S, set: StrSet) -> Info<K> {
        Info {
            exact: Some(set),
            prefix: StrSet::new(),
            suffix: StrSet::new(),
            q: GramQuery::All,
        }
        .normalize(sc)
    }

    fn empty_string<S: GramScheme<Key = K>>(sc: &S) -> Info<K> {
        Info::exact(sc, one(Vec::new()))
    }

    /// Matches anything: no information.
    fn anything() -> Info<K> {
        Info {
            exact: None,
            prefix: one(Vec::new()),
            suffix: one(Vec::new()),
            q: GramQuery::All,
        }
    }

    /// Convert to prefix/suffix form, moving the exact strings' grams into `q`.
    fn into_inexact<S: GramScheme<Key = K>>(self, sc: &S) -> Info<K> {
        match self.exact {
            None => self,
            Some(set) => Info {
                prefix: set.iter().map(|s| trim_prefix(s)).collect(),
                suffix: set.iter().map(|s| trim_suffix(s)).collect(),
                q: exact_query(sc, &set),
                exact: None,
            },
        }
    }

    fn normalize<S: GramScheme<Key = K>>(mut self, sc: &S) -> Info<K> {
        if let Some(set) = &self.exact
            && set.len() > MAX_EXACT
        {
            self = self.into_inexact(sc);
        }
        if self.exact.is_none() {
            self.prefix = cap_affix(std::mem::take(&mut self.prefix), true);
            self.suffix = cap_affix(std::mem::take(&mut self.suffix), false);
        }
        self
    }

    /// Strings a match may start with, for boundary grams (exact strings
    /// count as prefixes).
    fn starts(&self) -> StrSet {
        match &self.exact {
            Some(set) => set.iter().map(|s| trim_prefix(s)).collect(),
            None => self.prefix.clone(),
        }
    }

    fn ends(&self) -> StrSet {
        match &self.exact {
            Some(set) => set.iter().map(|s| trim_suffix(s)).collect(),
            None => self.suffix.clone(),
        }
    }

    fn own_query<S: GramScheme<Key = K>>(&self, sc: &S) -> GramQuery<K> {
        match &self.exact {
            Some(set) => exact_query(sc, set),
            None => self.q.clone(),
        }
    }

    /// The final required-gram query.
    fn into_query<S: GramScheme<Key = K>>(self, sc: &S) -> GramQuery<K> {
        self.own_query(sc)
    }
}

fn concat<S: GramScheme>(sc: &S, x: Info<S::Key>, y: Info<S::Key>) -> Info<S::Key> {
    if let (Some(a), Some(b)) = (&x.exact, &y.exact)
        && a.len() * b.len() <= MAX_EXACT
    {
        let mut set = StrSet::new();
        for s in a {
            for t in b {
                let mut st = s.clone();
                st.extend_from_slice(t);
                set.insert(st);
            }
        }
        return Info::exact(sc, set);
    }
    let x_ends = x.ends();
    let y_starts = y.starts();
    // Grams that straddle the boundary: some (end of x) + (start of y) occurs.
    let cross = if x_ends.len() * y_starts.len() <= MAX_CROSS {
        GramQuery::or(x_ends.iter().flat_map(|s| {
            y_starts.iter().map(move |p| {
                let mut sp = s.clone();
                sp.extend_from_slice(p);
                GramQuery::of_covering(sc, &sp)
            })
        }))
    } else {
        GramQuery::All
    };
    let prefix = match &x.exact {
        Some(a) => {
            let mut set = StrSet::new();
            for s in a {
                for p in &y_starts {
                    let mut sp = s.clone();
                    sp.extend_from_slice(p);
                    set.insert(trim_prefix(&sp));
                }
            }
            set
        }
        None => x.prefix.clone(),
    };
    let suffix = match &y.exact {
        Some(b) => {
            let mut set = StrSet::new();
            for s in &x_ends {
                for t in b {
                    let mut st = s.clone();
                    st.extend_from_slice(t);
                    set.insert(trim_suffix(&st));
                }
            }
            set
        }
        None => y.suffix.clone(),
    };
    Info {
        exact: None,
        prefix,
        suffix,
        q: GramQuery::and([x.own_query(sc), y.own_query(sc), cross]),
    }
    .normalize(sc)
}

fn alternate<S: GramScheme>(sc: &S, parts: Vec<Info<S::Key>>) -> Info<S::Key> {
    if parts.iter().all(|p| p.exact.is_some()) {
        let total: usize = parts
            .iter()
            .filter_map(|p| p.exact.as_ref())
            .map(|s| s.len())
            .sum();
        if total <= MAX_EXACT {
            let set = parts
                .into_iter()
                .filter_map(|p| p.exact)
                .flatten()
                .collect();
            return Info::exact(sc, set);
        }
    }
    let mut prefix = StrSet::new();
    let mut suffix = StrSet::new();
    let mut qs = Vec::with_capacity(parts.len());
    for p in parts {
        prefix.extend(p.starts());
        suffix.extend(p.ends());
        qs.push(p.own_query(sc));
    }
    Info {
        exact: None,
        prefix,
        suffix,
        q: GramQuery::or(qs),
    }
    .normalize(sc)
}

fn class_bytes(class: &Class) -> Option<BTreeSet<u8>> {
    let mut set = BTreeSet::new();
    match class {
        Class::Bytes(c) => {
            for r in c.ranges() {
                for b in r.start()..=r.end() {
                    set.insert(fold_byte(b));
                    if set.len() > MAX_CLASS {
                        return None;
                    }
                }
            }
        }
        Class::Unicode(c) => {
            // Only ASCII-only Unicode classes are expanded; anything that may
            // match a multi-byte character plans as "no information".
            for r in c.ranges() {
                if u32::from(r.end()) > 0x7F {
                    return None;
                }
                for ch in r.start()..=r.end() {
                    set.insert(fold_byte(ch as u8));
                    if set.len() > MAX_CLASS {
                        return None;
                    }
                }
            }
        }
    }
    Some(set)
}

fn analyze<S: GramScheme>(sc: &S, hir: &Hir) -> Info<S::Key> {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => Info::empty_string(sc),
        HirKind::Literal(lit) => Info::exact(sc, one(fold(&lit.0))),
        HirKind::Class(c) => match class_bytes(c) {
            // An empty class matches nothing; planning it as "anything" is
            // sound (just imprecise).
            Some(set) if !set.is_empty() => {
                Info::exact(sc, set.into_iter().map(|b| vec![b]).collect())
            }
            _ => Info::anything(),
        },
        HirKind::Capture(c) => analyze(sc, &c.sub),
        HirKind::Concat(hs) => {
            let mut it = hs.iter();
            let first = it
                .next()
                .map(|h| analyze(sc, h))
                .unwrap_or_else(|| Info::empty_string(sc));
            it.fold(first, |acc, h| concat(sc, acc, analyze(sc, h)))
        }
        HirKind::Alternation(hs) => alternate(sc, hs.iter().map(|h| analyze(sc, h)).collect()),
        HirKind::Repetition(r) => {
            let sub = analyze(sc, &r.sub);
            match (r.min, r.max) {
                (0, Some(1)) => alternate(sc, vec![Info::empty_string(sc), sub]),
                (0, _) => Info::anything(),
                (min, max) => {
                    let copies = min.min(3);
                    let mut acc = sub.clone();
                    for _ in 1..copies {
                        acc = concat(sc, acc, sub.clone());
                    }
                    if max == Some(min) && min <= 3 {
                        acc
                    } else {
                        // At least `copies` adjacent copies of sub, then more
                        // copies: the match still starts like acc and ends
                        // like one copy of sub.
                        let acc = acc.into_inexact(sc);
                        Info {
                            exact: None,
                            prefix: acc.prefix,
                            suffix: sub.ends(),
                            q: acc.q,
                        }
                        .normalize(sc)
                    }
                }
            }
        }
    }
}

/// Plan a query from its HIR (use [`lanternfish_core::Query::hir`], never a
/// re-parse of the raw pattern) over folded trigrams.
pub fn plan(hir: &Hir) -> GramQuery {
    plan_with(&TrigramScheme, hir)
}

/// Plan a query from its HIR over any [`GramScheme`]'s grams. Every exact
/// folded string the analysis keeps becomes the conjunction of the scheme's
/// [`GramScheme::covering`]; nothing else in the analysis depends on the
/// scheme, so soundness reduces to the scheme's G1 contract.
pub fn plan_with<S: GramScheme>(scheme: &S, hir: &Hir) -> GramQuery<S::Key> {
    analyze(scheme, hir).into_query(scheme)
}

/// True if the HIR contains text anchors (`\A`, `\z`).
///
/// Pass the HIR of the effective regex parsed with **multi-line** on (see
/// [`multi_line_hir`]): there `^`/`$` become line anchors and only true text
/// anchors remain `Look::Start`/`Look::End`. Under per-line matching text
/// anchors hold at every line edge, but over a whole buffer only at its ends,
/// so a whole-buffer prefilter is not a superset and must not be used.
pub fn has_text_anchors(hir: &Hir) -> bool {
    use regex_syntax::hir::Look;
    match hir.kind() {
        HirKind::Look(l) => matches!(l, Look::Start | Look::End),
        HirKind::Empty | HirKind::Literal(_) | HirKind::Class(_) => false,
        HirKind::Capture(c) => has_text_anchors(&c.sub),
        HirKind::Repetition(r) => has_text_anchors(&r.sub),
        HirKind::Concat(hs) | HirKind::Alternation(hs) => hs.iter().any(has_text_anchors),
    }
}

/// Parse a query's effective regex with multi-line mode on, exactly as
/// `regex::bytes::RegexBuilder::multi_line(true)` would.
pub fn multi_line_hir(query: &lanternfish_core::Query) -> anyhow::Result<Hir> {
    regex_syntax::ParserBuilder::new()
        .utf8(false)
        .multi_line(true)
        .build()
        .parse(&query.effective_regex())
        .map_err(|e| anyhow::anyhow!("query {}: {e}", query.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fold::gram_key;

    fn q(pattern: &str, is_regex: bool, case_sensitive: bool) -> lanternfish_core::Query {
        lanternfish_core::Query {
            id: "t".into(),
            class: lanternfish_core::QueryClass::C1,
            pattern: pattern.into(),
            is_regex,
            case_sensitive,
            filters: Default::default(),
            k: None,
        }
    }

    fn plan_of(p: &str, re: bool, cs: bool) -> GramQuery {
        plan(&q(p, re, cs).hir().unwrap())
    }

    fn g(s: &[u8; 3]) -> GramQuery {
        GramQuery::Gram(gram_key(s[0], s[1], s[2]))
    }

    #[test]
    fn literal_is_and_of_grams_folded() {
        let p = plan_of("HttpC", false, true);
        assert_eq!(p, GramQuery::and([g(b"htt"), g(b"ttp"), g(b"tpc")]));
        assert_eq!(plan_of("httpc", false, false), p);
    }

    #[test]
    fn alternation_is_or() {
        let p = plan_of("fooClient|FooClient|foo_client", true, true);
        match p {
            GramQuery::Or(xs) => assert_eq!(xs.len(), 2, "fooClient and FooClient fold together"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn no_literal_plans_all() {
        assert_eq!(plan_of("[A-Z]{3}[0-9]+", true, true), GramQuery::All);
        assert_eq!(plan_of("ab", false, true), GramQuery::All);
        assert_eq!(plan_of("a.*b", true, true), GramQuery::All);
    }

    #[test]
    fn anchored_regex_keeps_literal_grams() {
        let p = plan_of(r"^func [A-Za-z0-9_]+Handler\(", true, true);
        assert_ne!(p, GramQuery::All);
        assert!(p.eval(&|_| true));
        // `handler(` grams are required.
        let need = [
            g(b"han"),
            g(b"and"),
            g(b"ndl"),
            g(b"dle"),
            g(b"ler"),
            g(b"er("),
        ];
        for n in need {
            if let GramQuery::Gram(k) = n {
                assert!(
                    !p.eval(&|x| x != k),
                    "gram {} should be required",
                    crate::fold::gram_display(k)
                );
            }
        }
    }

    #[test]
    fn small_classes_expand() {
        // `ab[cd]e` => (abce | abde), both 2 grams + shared "ab?".
        let p = plan_of("ab[cd]e", true, true);
        assert!(p.eval(&|k| [gram_key(b'a', b'b', b'c'), gram_key(b'b', b'c', b'e')].contains(&k)));
        assert!(!p.eval(&|k| k == gram_key(b'a', b'b', b'c')));
    }

    #[test]
    fn text_anchor_detection() {
        let t = |p: &str| has_text_anchors(&multi_line_hir(&q(p, true, true)).unwrap());
        assert!(t(r"\Afoo"));
        assert!(t(r"foo\z"));
        assert!(t(r"(?:a|\A)foo"));
        assert!(!t(r"^foo$"));
        assert!(!t(r"\bfoo\B"));
    }
}
