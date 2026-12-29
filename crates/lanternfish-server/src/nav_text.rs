//! Concise text of the `lf_nav_*` tools (docs/design/nav.md §7.5): a
//! summary line of the exact counts, then one line per returned row,
//! `repo@ref:path:line:col [tier role kind|reason] text`.
//!
//! Built from the structured `results` alone (post-ACL), so it can say
//! nothing they do not. The rows are exactly the structured rows, in
//! order; [`crate::nav`] drops trailing rows until this text fits
//! [`MAX_CONCISE_BYTES`], so the text is never cut mid-row.

use serde_json::Value;

use crate::meta::Lines;
use crate::meta::starts::*;

/// Largest concise text (the deps tools' cap).
pub const MAX_CONCISE_BYTES: usize = crate::deps::MAX_CONCISE_BYTES;

fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}

fn n(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}

fn short_ref(r: &str) -> &str {
    r.strip_prefix("refs/heads/").unwrap_or(r)
}

/// `a 1, b 2` over the non-zero counts of an object.
fn counts(v: &Value) -> String {
    v.as_object()
        .map(|o| {
            o.iter()
                .filter_map(|(k, x)| x.as_u64().filter(|c| *c > 0).map(|c| format!("{k} {c}")))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default()
}

/// The concise text of a nav tool's `results`.
pub fn concise(tool: &str, r: &Value) -> String {
    let _ = tool;
    let c = &r["counts"];
    let mut out = Lines::default();
    let roles = counts(&c["by_role"]);
    out.push(format!(
        "{} occurrences of {} ({}; nav {}){}",
        n(c, "rows"),
        s(r, "symbol"),
        if roles.is_empty() {
            "none".into()
        } else {
            roles
        },
        s(r, "nav"),
        if n(c, "selected") != n(c, "rows") {
            format!(
                "; {} pass the {}",
                n(c, "selected"),
                if r.get("imports_filter").is_some() {
                    "filters"
                } else {
                    "roles filter"
                }
            )
        } else {
            String::new()
        }
    ));
    let cov = &r["coverage"];
    let search = counts(&cov["files_search"]);
    out.push(format!(
        "{AT_FILES}{} ({} syntactic{})",
        n(cov, "files"),
        n(cov, "files_syntactic"),
        if search.is_empty() {
            String::new()
        } else {
            format!("; search: {search}")
        }
    ));
    // With `from`: the import labels over every row, zeros included, so
    // "none imported" is said and not left out.
    if let (Some(from), Some(by)) = (r.get("from").and_then(Value::as_str), c.get("by_import")) {
        out.push(format!(
            "{AT_IMPORTS}{from}: imported {}, in_module {}, not_imported {}, unknown {}",
            n(by, "imported"),
            n(by, "in_module"),
            n(by, "not_imported"),
            n(by, "unknown")
        ));
    }
    if let Some(notes) = r.get("scope_notes") {
        let t = counts(notes);
        if !t.is_empty() {
            out.push(format!("{AT_EDGES}{t}"));
        }
    }
    let rows = r["results"].as_array().map_or(&[][..], Vec::as_slice);
    for row in rows {
        let label = match (row.get("kind"), row.get("reason")) {
            (Some(k), _) => format!(" {}", k.as_str().unwrap_or("")),
            (None, Some(x)) => format!(" ({})", x.as_str().unwrap_or("")),
            _ => String::new(),
        };
        let label = match row.get("import").and_then(Value::as_str) {
            Some(i) => format!("{label} {i}"),
            None => label,
        };
        let head = format!(
            "{}@{}:{}:{}:{} [{} {}{label}] ",
            s(row, "repo"),
            short_ref(s(row, "ref")),
            s(row, "path"),
            n(row, "line"),
            n(row, "col_start") + 1,
            s(row, "tier"),
            s(row, "role"),
        );
        let content = format!(
            "{}{}{}",
            s(row, "line_text"),
            if row.get("line_cut").and_then(Value::as_bool) == Some(true) {
                " …"
            } else {
                ""
            },
            if row.get("text_lossy").and_then(Value::as_bool) == Some(true) {
                crate::meta::LOSSY_MARK
            } else {
                ""
            }
        );
        out.quote(&head, &content);
    }
    // Rows on earlier pages (a page reached with a cursor, D47 item 3).
    let before = c.get("before").and_then(Value::as_u64);
    if let Some(b) = before {
        out.insert(
            2,
            format!(
                "{AT_PAGE}rows {}-{} of {}",
                b + u64::from(!rows.is_empty()),
                b + rows.len() as u64,
                n(c, "selected")
            ),
        );
    }
    let shown = before.unwrap_or(0) + rows.len() as u64;
    if shown < n(c, "selected") {
        let how = if r.get("cursor").is_some() {
            "pass results.cursor as cursor for the next page"
        } else {
            "raise limit, filter roles, or narrow the scope"
        };
        out.push(format!(
            "{AT_CUT}{} more rows ({how})",
            n(c, "selected") - shown
        ));
    }
    if n(c, "rows") == 0 {
        out.push(AT_NO_RESULTS.into());
    }
    out.join()
}

/// The concise text of `lf_nav_outline`'s `results`: a header naming the
/// file, its grammar and status and the exact counts, then one
/// `line:col kind name` line per listed definition (D47 item 1).
pub fn outline(r: &Value) -> String {
    let mut out = Lines::default();
    let grammar = r.get("grammar").and_then(Value::as_str).unwrap_or("none");
    out.push(format!(
        "{}@{}:{} (grammar {grammar}; {}; nav {})",
        s(r, "repo"),
        short_ref(s(r, "ref")),
        s(r, "path"),
        s(r, "status"),
        s(r, "nav"),
    ));
    let listed = r["symbols"].as_array().map_or(0, Vec::len) as u64;
    // A page reached with a cursor says where it is, as `concise` does, so
    // a last page does not read as a short list (D47 item 3).
    let mut counts = match r.get("before").and_then(Value::as_u64) {
        Some(b) => format!(
            "{} definitions, {}-{} listed on this page",
            n(r, "total"),
            b + u64::from(listed > 0),
            b + listed
        ),
        None => format!("{} definitions, {listed} listed", n(r, "total")),
    };
    if n(r, "in_error_regions") > 0 {
        counts.push_str(&format!(
            "; {} in parse-error regions, not listed",
            n(r, "in_error_regions")
        ));
    }
    if r.get("parse_errors").and_then(Value::as_bool) == Some(true) {
        counts.push_str("; the parse found errors, so some may be missing");
    }
    out.push(counts);
    for e in r["symbols"].as_array().map_or(&[][..], Vec::as_slice) {
        out.push(format!(
            "{}:{} {} {}{}",
            n(e, "line"),
            n(e, "col_start") + 1,
            s(e, "kind"),
            s(e, "name"),
            if e.get("name_cut").and_then(Value::as_bool) == Some(true) {
                " (name not exact)"
            } else {
                ""
            }
        ));
    }
    out.join()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(i: u64) -> Value {
        json!({"repo": "r", "ref": "refs/heads/main", "path": "a.go", "line": i,
               "col_start": 4, "col_end": 7, "line_text": "x".repeat(400),
               "tier": "syntactic", "role": "code", "grammar": "go"})
    }

    #[test]
    fn every_name_stays_on_its_line_and_content_is_unchanged() {
        use crate::meta::line_tests::assert_one_line_each;
        let odd = "a\r\u{2028}\u{202e}\tb";
        let row = |label: &str| {
            json!({"repo": "h/a", "ref": "refs/heads/main", "path": "p.go", "line": 2,
                   "col_start": 0, "tier": "syntactic", "role": "code", "line_text": odd,
                   label: "function"})
        };
        let r = json!({"symbol": "foo", "nav": "available", "counts": {"rows": 2, "selected": 2},
                       "results": [row("kind"), row("reason")]});
        assert_one_line_each("nav", &r, &["line_text"], |r| {
            concise("lf_nav_references", r)
        });
        let t = concise("lf_nav_references", &r);
        assert!(
            t.contains(&format!(
                "h/a@main:p.go:2:1 [syntactic code function] {odd}"
            )),
            "{t}"
        );
        let r = json!({"repo": "h/a", "ref": "refs/heads/main", "path": "p.go", "grammar": "go",
                       "status": "parsed", "nav": "available", "total": 1,
                       "symbols": [{"line": 1, "col_start": 0, "kind": "function", "name": "f"}]});
        assert_one_line_each("outline", &r, &[], outline);
    }

    fn results(n_rows: u64) -> Value {
        json!({"symbol": "foo", "tool_order": "references", "roles_filter": null,
               "tiers_ran": ["syntactic", "search"], "nav": "available",
               "results": (1..=n_rows).map(row).collect::<Vec<_>>(),
               "counts": {"rows": 500, "selected": 500, "returned": n_rows,
                          "by_role": {"code": 500, "definition": 0}, "by_tier": {}},
               "coverage": {"files": 1, "files_syntactic": 1, "files_search": {}}})
    }

    #[test]
    fn rows_and_counts_render() {
        let t = concise("lf_nav_references", &results(2));
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines[0], "500 occurrences of foo (code 500; nav available)");
        assert_eq!(lines[1], "files: 1 (1 syntactic)");
        assert!(lines[2].starts_with("r@main:a.go:1:5 [syntactic code] xxx"));
        assert_eq!(lines.len(), 5);
        assert!(lines[4].starts_with("… 498 more rows"));
    }

    #[test]
    fn outline_renders_the_file_and_its_definitions() {
        let r = json!({"repo": "r", "ref": "refs/heads/main", "path": "a.go",
                       "indexed_commit": "c", "nav": "available", "grammar": "go",
                       "status": "parsed", "in_error_regions": 1, "parse_errors": true,
                       "symbols": [{"name": "Foo", "kind": "function", "line": 3,
                                    "col_start": 5, "col_end": 8}],
                       "total": 1});
        let t = outline(&r);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines[0], "r@main:a.go (grammar go; parsed; nav available)");
        assert!(lines[1].starts_with("1 definitions, 1 listed; 1 in parse-error regions"));
        assert_eq!(lines[2], "3:6 function Foo");
        assert_eq!(lines.len(), 3);
    }

    #[test]
    fn a_later_outline_page_says_where_it_is() {
        let r = json!({"repo": "r", "ref": "refs/heads/main", "path": "a.go",
                       "indexed_commit": "c", "nav": "available", "grammar": "go",
                       "status": "parsed", "in_error_regions": 0, "parse_errors": false,
                       "symbols": [{"name": "Foo", "kind": "function", "line": 90,
                                    "col_start": 5, "col_end": 8},
                                   {"name": "Bar", "kind": "function", "line": 95,
                                    "col_start": 5, "col_end": 8}],
                       "total": 32, "before": 30});
        let t = outline(&r);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines[1], "32 definitions, 31-32 listed on this page");
        assert_eq!(lines.len(), 4);
    }

    #[test]
    fn a_later_page_says_where_it_is() {
        let mut r = results(2);
        r["counts"]["before"] = json!(10);
        r["cursor"] = json!("lfc1.x");
        let t = concise("lf_nav_references", &r);
        let lines: Vec<&str> = t.lines().collect();
        assert_eq!(lines[2], "page: rows 11-12 of 500");
        assert_eq!(
            lines.last().unwrap(),
            &"… 488 more rows (pass results.cursor as cursor for the next page)"
        );
    }

    #[test]
    fn text_grows_linearly_with_rows() {
        // The cap in `nav::call` trims rows until the text fits; a row is
        // bounded by the line budget, so the cap is reachable.
        let a = concise("lf_nav_definitions", &results(10)).len();
        let b = concise("lf_nav_definitions", &results(20)).len();
        assert!(b > a && b - a < 10 * 500, "{a} {b}");
        assert!(concise("lf_nav_definitions", &results(200)).len() > MAX_CONCISE_BYTES);
    }
}
