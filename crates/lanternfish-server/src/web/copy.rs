//! Copy as tool call and copy citation (design `web-ui.md` §17.5).
//!
//! - **The call block.** A closed `<details class="call" id="call">` with
//!   the exact tool name and arguments a page sent, as one JSON document
//!   `{"name", "arguments"}` (MCP `tools/call` parameters). `snapshot` is
//!   removed; nothing else is added, removed or re-spelled. The arguments
//!   are the `Value` the page passed to the tool (or the pure function
//!   that built it), never a value read back from an answer.
//! - **Placeholder characters** ([`html::is_placeholder`]) are written as
//!   JSON `\uXXXX`, so the text holds none, stays valid JSON and decodes to
//!   exactly the arguments sent (R7). The block is written line by line,
//!   each line through [`Html::text`], joined by a constant newline.
//! - **Fixed shape.** The block's tags depend only on the tool name, so
//!   hostile and benign requests give the same skeleton (R15).
//! - **The citation** (on `/file` only): `repo@ref:path[:La[-Lb]]`, the
//!   commit shown, and the absolute permalink made from the configured
//!   public origin. A citation with a placeholder character is shown
//!   marked, says so, and gets no Copy button (R9).

use std::fmt::Write as _;

use serde_json::{Value, json};

use crate::web::html::{Html, is_placeholder};

/// The copy text of a call: `{"name", "arguments"}` pretty-printed, with
/// `snapshot` removed from the arguments and every placeholder character
/// escaped as `\uXXXX`.
pub fn call_json(tool: &str, args: &Value) -> String {
    let mut a = args.clone();
    if let Some(o) = a.as_object_mut() {
        // Lease-bound tokens are the page's, not something to copy.
        o.remove("snapshot");
        o.remove("cursor");
    }
    let doc = json!({"name": tool, "arguments": a});
    let pretty = serde_json::to_string_pretty(&doc).unwrap_or_default();
    // Outside strings the serializer writes only ASCII punctuation,
    // digits, literals and whitespace, so every placeholder character is
    // inside a string, where `\uXXXX` decodes to it. All of them are in the
    // BMP. `serde_json` already escapes C0 controls, `"` and `\`, so a
    // newline left in the text is a formatting line break and is kept.
    let mut out = String::with_capacity(pretty.len());
    for c in pretty.chars() {
        if is_placeholder(c) && c != '\n' {
            let _ = write!(out, "\\u{:04x}", c as u32);
        } else {
            out.push(c);
        }
    }
    out
}

/// The sentence on whether an agent can make the same call: keyed by the
/// tool name only, never by arguments or configuration (R15).
fn agent_note(tool: &str) -> &'static str {
    match tool {
        "search_code" | "explain_query" => {
            "On some tool sets an agent's <code>context</code> argument is refused."
        }
        "lf_nav_definitions" | "lf_nav_references" => {
            "An agent needs code navigation on its tool set for this call."
        }
        "compare_revisions" => {
            "Only the web UI accepts <code>path</code> (one file, by its exact name); an agent \
             selects files with <code>path_glob</code>."
        }
        _ => "",
    }
}

/// Other calls the page may have made, in one sentence (not shown), by
/// tool name only (R15). Conditional, because which ones ran depends on
/// the answer: an error page made only the call shown.
fn others_note(tool: &str) -> &'static str {
    match tool {
        "read_file" => {
            " Depending on the answer, the page may also have read further windows, listed refs and, with navigation on, read the file's outline; any such calls are not shown."
        }
        "list_tree" => {
            " Depending on the answer, the page may also have listed refs and read a README; any such calls are not shown."
        }
        "list_refs" => " The page may have made other calls first; any such calls are not shown.",
        _ => "",
    }
}

/// A citation (`/file` only): what was shown, and where.
#[derive(Debug, Clone, Copy)]
pub struct Cite<'a> {
    /// Repo id shown.
    pub repo: &'a str,
    /// Full ref name shown.
    pub ref_name: &'a str,
    /// Path shown.
    pub path: &'a str,
    /// Full `indexed_commit` shown.
    pub commit: &'a str,
    /// The selection, from `lines`.
    pub sel: Option<(u64, u64)>,
    /// The page's permalink (relative, with the selection).
    pub permalink: &'a str,
    /// The configured public origin (`scheme://host[:port]`).
    pub origin: &'a str,
}

/// `:La` or `:La-Lb` for a selection.
pub fn lines_suffix(sel: Option<(u64, u64)>) -> String {
    match sel {
        None => String::new(),
        Some((a, b)) if a == b => format!(":L{a}"),
        Some((a, b)) => format!(":L{a}-L{b}"),
    }
}

/// The citation's three lines as text (tests and the Copy button read the
/// same thing from the page).
pub fn cite_text(c: &Cite<'_>) -> String {
    format!(
        "{}@{}:{}{}\ncommit {}\n{}{}",
        c.repo,
        c.ref_name,
        c.path,
        lines_suffix(c.sel),
        c.commit,
        c.origin,
        c.permalink
    )
}

/// The call block (and, on `/file`, the citation), after the honesty
/// panel. `tool` and `args` are the call the page sent.
pub fn block(h: &mut Html, tool: &str, args: &Value, cite: Option<&Cite<'_>>) {
    h.raw("<details class=\"call\" id=\"call\"><summary>Tool call</summary>");
    h.raw("<p class=\"meta\">The call this page sent to <code>")
        .text(tool)
        .raw("</code>, as MCP <code>tools/call</code> parameters; over HTTP, post the <code>arguments</code> object to <code>/v1/tools/")
        .text(tool)
        .raw("</code>. Without the snapshot token: omit it, or pass your own.")
        .raw(others_note(tool))
        .raw(" ")
        .raw(agent_note(tool))
        .raw("</p>");
    h.raw("<p class=\"copyrow\" aria-live=\"polite\"><button type=\"button\" class=\"copy\" hidden data-copy=\"call-json\">Copy call</button></p><pre class=\"calljson\" id=\"call-json\">");
    let text = call_json(tool, args);
    for (i, line) in text.split('\n').enumerate() {
        if i > 0 {
            h.raw("\n");
        }
        h.text(line);
    }
    h.raw("</pre>");
    if let Some(c) = cite {
        citation(h, c);
    }
    if tool == "read_file" {
        h.raw("<p class=\"meta\">Run later, this reads the ref's current tip; compare its <code>indexed_commit</code> with the commit below.</p>");
    }
    h.raw("</details>");
}

fn citation(h: &mut Html, c: &Cite<'_>) {
    let marked = [c.repo, c.ref_name, c.path]
        .iter()
        .any(|s| s.chars().any(is_placeholder));
    h.raw("<h2 class=\"citeh\">Citation</h2>");
    if marked {
        h.raw("<p class=\"warn\" role=\"note\">This citation contains characters shown as U+XXXX; copy the permalink instead.</p>");
    } else {
        h.raw("<p class=\"copyrow\" aria-live=\"polite\"><button type=\"button\" class=\"copy\" hidden data-copy=\"cite\">Copy citation</button></p>");
    }
    let head = format!("{}@{}:{}", c.repo, c.ref_name, c.path);
    h.raw("<pre class=\"cite\" id=\"cite\"")
        .attr("data-origin", c.origin)
        .raw("><span class=\"cite-head\">")
        .text(&head)
        .raw("</span><span class=\"cite-lines\">")
        .text(&lines_suffix(c.sel))
        .raw("</span>\ncommit ")
        .text(c.commit)
        .raw("\n<span class=\"cite-url\">")
        .text(c.origin)
        .text(c.permalink)
        .raw("</span></pre>");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_round_trips_and_holds_no_placeholder() {
        let args = json!({
            "path": "a\u{202E}b\u{7f}\u{85}\n\"\\x\u{2066}",
            "refs": ["r\u{200E}", "plain"],
            "k": 5,
            "snapshot": "tok",
        });
        let s = call_json("read_file", &args);
        // The only placeholder characters left are the formatting newlines.
        assert!(!s.chars().any(|c| is_placeholder(c) && c != '\n'));
        assert!(!s.contains("snapshot") && !s.contains("tok"));
        let back: Value = serde_json::from_str(&s).unwrap();
        let mut want = args.clone();
        want.as_object_mut().unwrap().remove("snapshot");
        assert_eq!(back, json!({"name": "read_file", "arguments": want}));
        assert!(s.contains("\\u202e") && s.contains("\\u007f") && s.contains("\\u0085"));
    }

    #[test]
    fn written_block_has_no_placeholder_span() {
        let mut h = Html::new();
        block(
            &mut h,
            "glob",
            &json!({"pattern": "x\u{202E}\u{1b}<b>&'\""}),
            None,
        );
        let t = h.finish();
        assert!(!t.contains("class=\"ph\""), "{t}");
        assert!(!t.contains('\u{202E}'), "{t}");
        assert!(t.contains("&lt;b&gt;&amp;&#39;"), "{t}");
    }

    #[test]
    fn citation_forms() {
        let c = |sel| Cite {
            repo: "h/r",
            ref_name: "refs/heads/main",
            path: "a/b.go",
            commit: "abc",
            sel,
            permalink: "/file?x",
            origin: "https://lf.example",
        };
        assert_eq!(
            cite_text(&c(None)),
            "h/r@refs/heads/main:a/b.go\ncommit abc\nhttps://lf.example/file?x"
        );
        assert!(cite_text(&c(Some((3, 3)))).starts_with("h/r@refs/heads/main:a/b.go:L3\n"));
        assert!(cite_text(&c(Some((3, 5)))).starts_with("h/r@refs/heads/main:a/b.go:L3-L5\n"));
    }
}
