//! A search program: what the request core runs (design §5.2).
//!
//! A program is a **content formula** over content atoms plus a conjunction
//! of **filter groups**:
//!
//! - content atoms are evaluated per *document* (one unique blob): an atom
//!   is true when the document has at least one matching line. The formula
//!   combines atoms with AND, OR and NOT;
//! - filter groups (`repo:`, `file:`, `lang:`, the structured `scope.path`)
//!   are evaluated per *occurrence* `(repo, ref, path)`, because one blob
//!   sits at many repos and paths. Each group is an OR of filters of one
//!   kind, optionally negated, and all groups must pass.
//!
//! A group `(repo, ref, path)` matches when its occurrence passes every
//! filter group and its document satisfies the formula. Its lines are the
//! union of the lines matched by the **positive** atoms (those not under a
//! NOT). Every program has at least one positive atom on every branch
//! (checked at construction), so a matching group always has a line: a
//! query with no content term would have to be answered from file names,
//! where the index cannot see binary and oversized files, so it is refused
//! with a pointer to `glob` instead of being answered short.

use lanternfish_core::Query;
use regex::bytes::Regex;

use crate::admission::check_query;
use crate::canon::PathGlob;
use crate::error::{ErrorCode, ToolError};
use crate::lang::Lang;

/// A content formula node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CNode {
    /// Content atom by index into [`Program::atoms`].
    Atom(usize),
    /// All of.
    And(Vec<CNode>),
    /// Any of.
    Or(Vec<CNode>),
    /// Not.
    Not(Box<CNode>),
}

/// An occurrence filter.
#[derive(Debug, Clone)]
pub enum Filter {
    /// `repo:` regex over the repo id's bytes (unanchored, as in Zoekt).
    /// Compiled like content atoms (D3): Unicode off, so case folding is
    /// ASCII-only and `.` matches one byte.
    Repo(Regex),
    /// `file:` regex over the path's bytes (unanchored), as `Repo`.
    File(Regex),
    /// `lang:` (by path, [`crate::lang`]).
    Lang(&'static Lang),
    /// The structured `scope.path` glob (anchored).
    Path(PathGlob),
}

impl Filter {
    fn matches(&self, repo: &str, path: &str) -> bool {
        match self {
            Filter::Repo(r) => r.is_match(repo.as_bytes()),
            Filter::File(r) => r.is_match(path.as_bytes()),
            Filter::Lang(l) => l.matches(path),
            Filter::Path(g) => g.matches(path),
        }
    }

    fn is_repo(&self) -> bool {
        matches!(self, Filter::Repo(_))
    }
}

/// An OR of filters of one kind, optionally negated.
#[derive(Debug, Clone)]
pub struct FilterGroup {
    /// `-repo:x`, `-(file:a or file:b)`.
    pub negated: bool,
    /// The alternatives (non-empty).
    pub alts: Vec<Filter>,
}

impl FilterGroup {
    /// One positive filter.
    pub fn one(f: Filter) -> Self {
        FilterGroup {
            negated: false,
            alts: vec![f],
        }
    }

    /// Does the occurrence pass?
    pub fn matches(&self, repo: &str, path: &str) -> bool {
        self.negated != self.alts.iter().any(|f| f.matches(repo, path))
    }
}

/// A validated search program.
#[derive(Debug, Clone)]
pub struct Program {
    atoms: Vec<Query>,
    content: CNode,
    filters: Vec<FilterGroup>,
    positive: Vec<bool>,
}

fn has_positive(n: &CNode) -> bool {
    match n {
        CNode::Atom(_) => true,
        CNode::Not(_) => false,
        CNode::And(xs) => xs.iter().any(has_positive),
        CNode::Or(xs) => !xs.is_empty() && xs.iter().all(has_positive),
    }
}

fn mark(n: &CNode, pos: bool, out: &mut [bool]) {
    match n {
        CNode::Atom(i) => {
            if pos {
                out[*i] = true;
            }
        }
        CNode::Not(x) => mark(x, false, out),
        CNode::And(xs) | CNode::Or(xs) => xs.iter().for_each(|x| mark(x, pos, out)),
    }
}

fn atoms_in_range(n: &CNode, len: usize) -> bool {
    match n {
        CNode::Atom(i) => *i < len,
        CNode::Not(x) => atoms_in_range(x, len),
        CNode::And(xs) | CNode::Or(xs) => {
            !xs.is_empty() && xs.iter().all(|x| atoms_in_range(x, len))
        }
    }
}

impl Program {
    /// A one-pattern program (the structured `search_code` form).
    pub fn single(q: Query) -> Result<Self, ToolError> {
        Self::new(vec![q], CNode::Atom(0), Vec::new())
    }

    /// Validate atoms (the §8.4 limits) and the formula.
    pub fn new(
        atoms: Vec<Query>,
        content: CNode,
        filters: Vec<FilterGroup>,
    ) -> Result<Self, ToolError> {
        for q in &atoms {
            check_query(q)?;
        }
        if !atoms_in_range(&content, atoms.len()) || filters.iter().any(|g| g.alts.is_empty()) {
            return Err(ToolError::internal());
        }
        if !has_positive(&content) {
            return Err(ToolError::new(ErrorCode::InvalidQuery)
                .detail("every alternative needs a content term that is not negated")
                .hint("to find files by name or path use glob(...); to exclude content, add a positive term"));
        }
        let mut positive = vec![false; atoms.len()];
        mark(&content, true, &mut positive);
        Ok(Program {
            atoms,
            content,
            filters,
            positive,
        })
    }

    /// Add a filter group (e.g. the structured `scope.path`).
    pub fn and_filter(mut self, g: FilterGroup) -> Self {
        self.filters.push(g);
        self
    }

    /// The content atoms.
    pub fn atoms(&self) -> &[Query] {
        &self.atoms
    }

    /// The formula.
    pub fn content(&self) -> &CNode {
        &self.content
    }

    /// Is atom `i` positive (its lines are returned)?
    pub fn is_positive(&self, i: usize) -> bool {
        self.positive[i]
    }

    /// The filter groups (all must pass).
    pub fn filters(&self) -> &[FilterGroup] {
        &self.filters
    }

    /// Does the occurrence pass every filter group?
    pub fn occ_passes(&self, repo: &str, path: &str) -> bool {
        self.filters.iter().all(|g| g.matches(repo, path))
    }

    /// Does the program have any occurrence filter (`repo:`, `file:`,
    /// `lang:`, `scope.path`)? `search_sets` `within: file` merges terms
    /// only when none has its own.
    pub fn has_filters(&self) -> bool {
        !self.filters.is_empty()
    }

    /// Does the request constrain paths (`scope.path`, `file:` or `lang:`,
    /// negated or not)? Only then does `search_code` list path-only files
    /// in `skipped[]` (design §17.2).
    pub fn has_path_predicate(&self) -> bool {
        self.filters
            .iter()
            .any(|g| g.alts.iter().any(|f| !f.is_repo()))
    }

    /// Can any occurrence in `repo` pass? Exact for repo-only groups (every
    /// group is single-kind), so a repo excluded by `repo:` is dropped from
    /// the scope before its skips are computed.
    pub fn repo_may_pass(&self, repo: &str) -> bool {
        self.filters
            .iter()
            .filter(|g| g.alts.iter().all(Filter::is_repo))
            .all(|g| g.matches(repo, ""))
    }

    /// Evaluate the formula given each atom's truth on one document.
    pub fn eval(&self, truth: &[bool]) -> bool {
        fn go(n: &CNode, t: &[bool]) -> bool {
            match n {
                CNode::Atom(i) => t[*i],
                CNode::Not(x) => !go(x, t),
                CNode::And(xs) => xs.iter().all(|x| go(x, t)),
                CNode::Or(xs) => xs.iter().any(|x| go(x, t)),
            }
        }
        go(&self.content, truth)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lanternfish_core::QueryClass;

    fn q(p: &str) -> Query {
        Query {
            id: "t".into(),
            class: QueryClass::C1,
            pattern: p.into(),
            is_regex: false,
            case_sensitive: true,
            filters: Default::default(),
            k: None,
        }
    }

    #[test]
    fn positivity() {
        use CNode::*;
        let ok = |n: CNode| Program::new(vec![q("a"), q("b")], n, vec![]).is_ok();
        assert!(ok(Atom(0)));
        assert!(ok(And(vec![Atom(0), Not(Box::new(Atom(1)))])));
        assert!(!ok(Not(Box::new(Atom(0)))));
        assert!(!ok(Or(vec![Atom(0), Not(Box::new(Atom(1)))])));
        assert!(ok(Or(vec![Atom(0), Atom(1)])));
        assert!(!ok(Atom(2)), "out of range");
        let p = Program::new(
            vec![q("a"), q("b")],
            And(vec![Atom(0), Not(Box::new(Atom(1)))]),
            vec![],
        )
        .unwrap();
        assert!(p.is_positive(0) && !p.is_positive(1));
        assert!(p.eval(&[true, false]) && !p.eval(&[true, true]));
    }
}
