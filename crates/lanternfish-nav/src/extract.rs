//! `extract`: one parse of one `(grammar, content)` into a [`NavRecord`]
//! (docs/design/nav.md §4.1), under the deterministic limits of §4.4.
//!
//! Order of work, each step able to end the blob with a failure status:
//! pre-scans (`too_large`, `long_lines`, `too_deep`); the parse with a
//! counting progress callback (`parse_budget`); the tree size
//! (`node_budget`); the query cursor's sibling-scan cost (`node_budget`,
//! see [`sibling_scan_cost`]); the comment, string and error walk (an iterative
//! `TreeCursor` loop, so nesting depth cannot overflow our stack); the
//! definition query with a match limit and a counting progress callback
//! (`node_budget`, with every partial result discarded).
//!
//! tree-sitter calls the parse progress callback once per 100 parse
//! operations (`OP_COUNT_PER_PARSER_CALLBACK_CHECK` in `lib/src/parser.c`
//! 0.27.2), so the count is a function of the input and the library
//! version (design F15). It is **not** called while a lexer or external
//! scanner runs (F16 is false), so a scanner that loops is stopped only by
//! the worker's wall-clock backstop; the in-process backend has no defence
//! against it.

use std::cell::RefCell;
use std::ops::ControlFlow;

use tree_sitter::{Node, ParseOptions, Parser, QueryCursor, QueryCursorOptions, StreamingIterator};

use crate::imports::{self, ImportStatus, ImportTable};
use crate::lang::Grammar;
use crate::limits::{NavLimits, prescan};
use crate::queries::{DefQuery, Spec, def_query, language, spec};
use crate::record::{Def, ErrorSpan, NavRecord, NonCode, SpanClass, Status, overlaps_any};

/// What `extract` returns: the record, plus the work counters (not part of
/// the record; they feed operator stats and the determinism test).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extracted {
    pub record: NavRecord,
    /// Parse progress callbacks seen (0 if the parse never ran).
    pub parse_callbacks: u64,
    /// The file's imports ([`crate::imports`]). Not part of the record,
    /// and so not stored or sent by the worker yet.
    pub imports: ImportTable,
}

thread_local! {
    /// One parser per thread, as the design's runner has one per worker
    /// thread. `set_language` is called per blob (cheap).
    static PARSER: RefCell<Parser> = RefCell::new(Parser::new());
}

/// Parse `content` as `grammar` under `limits`.
pub fn extract(grammar: Grammar, content: &[u8], limits: &NavLimits) -> Extracted {
    match def_query(grammar) {
        Ok(dq) => extract_with_query(grammar, content, limits, dq),
        Err(_) => Extracted {
            record: NavRecord::failed(
                prescan(grammar, content, limits).unwrap_or(Status::GrammarUnavailable),
            ),
            parse_callbacks: 0,
            imports: ImportTable::unknown(ImportStatus::Unreadable),
        },
    }
}

/// [`extract`] with an explicit definition query (tests compare the stock
/// query alone against stock plus supplement).
pub fn extract_with_query(
    grammar: Grammar,
    content: &[u8],
    limits: &NavLimits,
    dq: &DefQuery,
) -> Extracted {
    if let Some(status) = prescan(grammar, content, limits) {
        return Extracted {
            record: NavRecord::failed(status),
            parse_callbacks: 0,
            imports: ImportTable::unknown(ImportStatus::Unreadable),
        };
    }
    PARSER.with(|p| extract_with(&mut p.borrow_mut(), grammar, dq, content, limits))
}

fn extract_with(
    parser: &mut Parser,
    grammar: Grammar,
    dq: &DefQuery,
    content: &[u8],
    limits: &NavLimits,
) -> Extracted {
    let failed = |status, parse_callbacks| Extracted {
        record: NavRecord::failed(status),
        parse_callbacks,
        imports: ImportTable::unknown(ImportStatus::Unreadable),
    };
    if parser.set_language(&language(grammar)).is_err() {
        return failed(Status::GrammarUnavailable, 0);
    }
    let budget = limits.parse_budget(content.len());
    let mut callbacks = 0u64;
    let mut over = false;
    let mut on_progress = |_: &tree_sitter::ParseState| {
        callbacks += 1;
        if callbacks > budget {
            over = true;
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let len = content.len();
    let tree = parser.parse_with_options(
        &mut |i, _| if i < len { &content[i..] } else { &[][..] },
        None,
        Some(ParseOptions::new().progress_callback(&mut on_progress)),
    );
    let Some(tree) = tree else {
        // "Call `reset` before parsing a different document" after a
        // callback-caused failure (tree-sitter docs, Parser::reset).
        parser.reset();
        let status = if over {
            Status::ParseBudget
        } else {
            Status::GrammarUnavailable
        };
        return failed(status, callbacks);
    };
    let root = tree.root_node();
    if root.descendant_count() as u64 > limits.node_budget(len) {
        return failed(Status::NodeBudget, callbacks);
    }
    if sibling_scan_cost(root, limits.scan_budget(len)) > limits.scan_budget(len) {
        return failed(Status::NodeBudget, callbacks);
    }
    let s = spec(grammar);
    let has_errors = root.has_error();
    let (noncode, errors) = walk(s, root, content);
    let Some(defs) = run_query(dq, root, content, limits, &errors) else {
        return failed(Status::NodeBudget, callbacks);
    };
    let has_errors = has_errors || !errors.is_empty();
    let imports = imports::collect(grammar, root, content, has_errors);
    Extracted {
        record: NavRecord {
            status: Status::Ok,
            has_errors,
            defs,
            noncode,
            errors,
        },
        parse_callbacks: callbacks,
        imports,
    }
}

/// The work the query cursor will spend scanning siblings: for every
/// visible node, the run of anonymous visible siblings after it (the
/// cursor's `has_later_named_siblings` scan stops at the first named one),
/// so a run of `r` anonymous nodes costs about `r * (r + 1) / 2`. Linear in
/// the tree; stops counting once past `cap`. Deterministic.
///
/// The scan of a sibling list uses the walk's own cursor and returns via
/// the parent: cloning a `TreeCursor` copies its whole depth-sized stack,
/// so one clone per sibling list made this function itself quadratic in
/// tree depth (a bracket-free `!!!!…x` chain hit the wall-clock backstop).
pub fn sibling_scan_cost(root: Node<'_>, cap: u64) -> u64 {
    let mut cost = 1u64; // the root
    let mut cursor = root.walk();
    'walk: loop {
        if cursor.goto_first_child() {
            // A new sibling list: score its anonymous runs.
            let mut run = 0u64;
            loop {
                if cursor.node().is_named() {
                    cost = cost.saturating_add(run * (run + 1) / 2 + 1);
                    run = 0;
                } else {
                    run += 1;
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
            cost = cost.saturating_add(run * (run + 1) / 2);
            if cost > cap {
                return cost;
            }
            // Back to the list's first child, where the walk goes on.
            let back = cursor.goto_parent() && cursor.goto_first_child();
            debug_assert!(back, "a sibling list has a parent and a first child");
            if !back {
                // Unreachable; fail closed rather than mis-walk.
                return u64::MAX;
            }
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                continue 'walk;
            }
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }
    cost
}

/// The comment, string and error spans, from one iterative pre-order walk.
fn walk(s: &Spec, root: Node<'_>, content: &[u8]) -> (Vec<NonCode>, Vec<ErrorSpan>) {
    let mut noncode: Vec<(usize, usize, SpanClass)> = Vec::new();
    let mut errors: Vec<(usize, usize)> = Vec::new();
    let mut cursor = root.walk();
    'walk: loop {
        let node = cursor.node();
        let kind = node.kind();
        let mut descend = true;
        if node.is_error() || node.is_missing() {
            errors.push((node.start_byte(), node.end_byte()));
            descend = false;
        } else if node.is_named() && s.comment_kinds.contains(&kind) {
            noncode.push((node.start_byte(), node.end_byte(), SpanClass::Comment));
            descend = false;
        } else if node.is_named() && s.string_kinds.contains(&kind) {
            // The string minus its direct interpolation children; then the
            // walk descends, so code inside an interpolation is visited.
            let mut at = node.start_byte();
            let mut c = node.walk();
            if c.goto_first_child() {
                loop {
                    let child = c.node();
                    if child.is_named() && s.interpolation_kinds.contains(&child.kind()) {
                        noncode.push((at, child.start_byte(), SpanClass::String));
                        at = child.end_byte();
                    }
                    if !c.goto_next_sibling() {
                        break;
                    }
                }
            }
            noncode.push((at, node.end_byte(), SpanClass::String));
        }
        if descend && cursor.goto_first_child() {
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                continue 'walk;
            }
            if !cursor.goto_parent() {
                break 'walk;
            }
        }
    }
    (
        merge_noncode(noncode, content),
        merge_errors(errors, content),
    )
}

/// Sort, drop empty spans, merge overlapping spans (the earlier keeps its
/// class) and same-class spans separated only by ASCII whitespace
/// (consecutive line comments become one span).
fn merge_noncode(mut v: Vec<(usize, usize, SpanClass)>, content: &[u8]) -> Vec<NonCode> {
    v.retain(|&(s, e, _)| e > s);
    v.sort_unstable_by_key(|&(s, e, c)| (s, std::cmp::Reverse(e), c));
    let mut out: Vec<(usize, usize, SpanClass)> = Vec::with_capacity(v.len());
    for (s, e, c) in v {
        if let Some(last) = out.last_mut() {
            let gap_is_space =
                s >= last.1 && content[last.1..s].iter().all(u8::is_ascii_whitespace);
            if s < last.1 || (c == last.2 && gap_is_space) {
                last.1 = last.1.max(e);
                continue;
            }
        }
        out.push((s, e, c));
    }
    out.into_iter()
        .map(|(s, e, class)| NonCode {
            start: s as u32,
            len: (e - s) as u32,
            class,
        })
        .collect()
}

/// Widen each error range to whole lines (a coarse region is safer than a
/// precise one), then sort and merge overlapping or touching ones. A
/// zero-width MISSING node still covers its line.
fn merge_errors(mut v: Vec<(usize, usize)>, content: &[u8]) -> Vec<ErrorSpan> {
    for r in &mut v {
        let start = content[..r.0.min(content.len())]
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |i| i + 1);
        let end_from = r.1.max(r.0).min(content.len());
        let end = content[end_from..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(content.len(), |i| end_from + i + 1);
        *r = (start, end);
    }
    v.retain(|&(s, e)| e > s);
    v.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(v.len());
    for (s, e) in v {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out.into_iter()
        .map(|(s, e)| ErrorSpan {
            start: s as u32,
            len: (e - s) as u32,
        })
        .collect()
}

/// Run the definition query. `None` when the match limit was exceeded or
/// the query budget ran out: finished matches may still have been
/// returned, but a partial def list would be a silent subset, so all are
/// discarded (design §4.4).
fn run_query(
    dq: &DefQuery,
    root: Node<'_>,
    content: &[u8],
    limits: &NavLimits,
    errors: &[ErrorSpan],
) -> Option<Vec<Def>> {
    let budget = limits.query_budget(content.len());
    let mut callbacks = 0u64;
    let mut over = false;
    let mut on_progress = |_: &tree_sitter::QueryCursorState| {
        callbacks += 1;
        if callbacks > budget {
            over = true;
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    };
    let mut cursor = QueryCursor::new();
    cursor.set_match_limit(limits.query_match_limit);
    // (start, len, pattern index, kind)
    let mut found: Vec<(u32, u32, usize, crate::record::DefKind)> = Vec::new();
    {
        let mut matches = cursor.matches_with_options(
            &dq.query,
            root,
            content,
            QueryCursorOptions::new().progress_callback(&mut on_progress),
        );
        while let Some(m) = matches.next() {
            let mut kind = None;
            let mut name = None;
            for c in m.captures() {
                if c.index == dq.name_capture {
                    name.get_or_insert(c.node);
                } else if let Some(k) = dq.role_kind[c.index as usize] {
                    kind.get_or_insert(k);
                }
            }
            // A match without a role capture (stock `@doc` only, Go's
            // var_spec / const_spec, `package_clause`) yields nothing.
            if let (Some(kind), Some(name)) = (kind, name) {
                let (s, e) = (name.start_byte(), name.end_byte());
                if e > s {
                    found.push((s as u32, (e - s) as u32, m.pattern_index, kind));
                }
            }
        }
    }
    if over || cursor.did_exceed_match_limit() {
        return None;
    }
    // One def per name range: the earliest pattern wins (stock before
    // supplement, then file order), a fixed tie-break independent of match
    // order. Overlapping ranges keep the earlier start (then the longer).
    found.sort_unstable_by_key(|&(s, l, p, _)| (s, std::cmp::Reverse(l), p));
    let mut defs: Vec<Def> = Vec::with_capacity(found.len());
    let mut end = 0u64;
    for (start, len, _, kind) in found {
        if !defs.is_empty() && u64::from(start) < end {
            continue;
        }
        // Defs inside parse-error regions are dropped: those rows are
        // `unparsed: parse_error_region` (design §3.1).
        if overlaps_any(errors, start, len) {
            continue;
        }
        defs.push(Def { start, len, kind });
        end = u64::from(start) + u64::from(len);
    }
    Some(defs)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(g: Grammar, src: &str) -> NavRecord {
        let r = extract(g, src.as_bytes(), &NavLimits::default()).record;
        assert_eq!(r.status, Status::Ok, "{g}: {src}");
        r.validate(src.len() as u64).unwrap();
        r
    }

    fn names(r: &NavRecord, src: &str) -> Vec<String> {
        r.defs
            .iter()
            .map(|d| {
                format!(
                    "{}:{}",
                    &src[d.start as usize..(d.start + d.len) as usize],
                    d.kind.name()
                )
            })
            .collect()
    }

    #[test]
    fn rust_method_and_function_dedupe_to_one_def() {
        let src = "struct S;\nimpl S { fn m(&self) {} }\nfn f() {}\n";
        let r = ok(Grammar::Rust, src);
        assert_eq!(names(&r, src), ["S:class", "m:method", "f:function"]);
    }

    #[test]
    fn line_comments_merge_and_template_substitutions_are_code() {
        let src = "// a\n// b\nlet x = `s ${y} t`;\n";
        let r = ok(Grammar::JavaScript, src);
        let spans: Vec<(&str, &str)> = r
            .noncode
            .iter()
            .map(|s| {
                (
                    &src[s.start as usize..(s.start + s.len) as usize],
                    s.class.name(),
                )
            })
            .collect();
        assert_eq!(
            spans,
            [
                ("// a\n// b", "comment"),
                ("`s ", "string"),
                (" t`", "string")
            ]
        );
        // The substitution node spans `${y}`, so `y` is outside every span.
        let y = src.find('y').unwrap() as u32;
        assert!(
            r.noncode
                .iter()
                .all(|s| y < s.start || y >= s.start + s.len)
        );
    }

    #[test]
    fn python_fstring_interpolation_is_code() {
        let src = "x = f\"a{y}b\"\n";
        let r = ok(Grammar::Python, src);
        let y = src.find('y').unwrap() as u32;
        assert!(
            r.noncode
                .iter()
                .all(|s| y < s.start || y >= s.start + s.len)
        );
        assert_eq!(r.noncode.len(), 2);
    }

    #[test]
    fn error_regions_are_whole_lines_and_drop_defs() {
        let src = "fn good() {}\nfn bad( {\n";
        let r = ok(Grammar::Rust, src);
        assert!(r.has_errors);
        assert!(!r.errors.is_empty());
        for e in &r.errors {
            let s = e.start as usize;
            let end = (e.start + e.len) as usize;
            assert!(s == 0 || src.as_bytes()[s - 1] == b'\n');
            assert!(end == src.len() || src.as_bytes()[end - 1] == b'\n');
        }
        assert!(names(&r, src).iter().all(|n| !n.starts_with("bad")));
    }
}
