//! The grouped text: what an agent of the `lean` arm gets unless it asks
//! for another `response_format`.
//!
//! The rows of `search_code` and `glob` stand under a header per run of
//! rows of one repository and ref, so that neither is written on every
//! line; the other tools keep their concise rows. The facts under the rows
//! are the concise ones, but for two: a status line ([`status`]) comes
//! first and stands for `complete: false (…)`, and `skipped[]` entries that
//! say the same share a line ([`skipped`]).
//!
//! ```text
//! repo host/acme/api@heads/main (2 files, 3 lines)
//! file src/retry/Policy.java
//!   41: matching line
//!   42- context line
//!   --
//!   88: matching line
//!   … 5 more matching lines
//! file src/retry/Retry.java
//!   7: matching line
//! answer: complete; 2 files shown; 50 repos in scope, default branches; …
//! ```
//!
//! No line begins with text of a repository: a name stands behind the word
//! of its line and content behind its number, so nothing a repository holds
//! reads as a line of ours. The rows are the JSON's, in its order.

use serde_json::{Value, json};

use crate::canon::{self, RefArg};
use crate::meta::starts::AT_SKIPPED;
use crate::meta::{LOSSY_NOTE, Lines, is_path_only, one_line};
use crate::tools::{LINE_CUT_NOTE, glob_marks, merged_lines, n, path_cut, rows, s, skipped_place};

/// How the lines of this text start that no other text has. (Those of the
/// facts are [`crate::meta::starts`]'s, whose list decides how every other
/// text writes a name; here none starts a line.)
macro_rules! starts {
    ($($name:ident = $text:literal,)*) => {
        $(pub(crate) const $name: &str = $text;)*
        /// Every start.
        #[cfg(test)]
        const ALL: &[&str] = &[$($name),*];
    };
}
starts! {
    AT_REPO = "repo ",
    AT_FILE = "file ",
    AT_ANSWER = "answer: ",
    AT_LINE = "  ",
    AT_LINE_GAP = "  --",
    AT_LINE_NOTE = "  … ",
}

/// The tools whose rows are grouped.
fn grouped(tool: &str) -> bool {
    matches!(tool, "search_code" | "glob")
}

/// The ref `full` as short as it can be written and still name it and no
/// other: `heads/X` for a branch that a call given `heads/X` finds. Never a
/// bare `X`, which a tag may share.
fn short_ref(full: &str) -> &str {
    let short = full.strip_prefix("refs/").unwrap_or(full);
    let is_branch = short.starts_with("heads/");
    match canon::ref_arg(short) {
        Ok(RefArg::Full(f)) if is_branch && f == full => short,
        _ => full,
    }
}

/// The rows of `env`, an answer of `tool`; `None` for a tool whose rows are
/// its concise ones.
pub(crate) fn rows_of(tool: &str, env: &Value) -> Option<Lines> {
    if !grouped(tool) {
        return None;
    }
    let all = rows(&env["results"]);
    let mut out = Lines::default();
    let place = |r: &Value| (s(r, "repo").to_owned(), s(r, "ref").to_owned());
    for group in all.chunk_by(|a, b| place(a) == place(b)) {
        let (repo, rf) = (s(&group[0], "repo"), short_ref(s(&group[0], "ref")));
        // A row of `repo_counts` is a whole ref: a line of its own.
        if group[0].get("file_count").is_some() {
            for row in group {
                out.push(format!(
                    "{AT_REPO}{repo}@{rf} {} lines in {} files{}",
                    n(row, "match_count"),
                    n(row, "file_count"),
                    if row["exact"] == json!(false) {
                        " (lower bound)"
                    } else {
                        ""
                    }
                ));
            }
            continue;
        }
        let files = group.len();
        let lines: usize = group.iter().map(|r| rows(&r["lines"]).len()).sum();
        let lines = match group[0].get("lines") {
            Some(_) => format!(", {lines} lines"),
            None => String::new(),
        };
        out.push(format!("{AT_REPO}{repo}@{rf} ({files} files{lines})"));
        for row in group {
            let path = s(row, "path");
            if tool == "glob" {
                out.push(format!("{AT_FILE}{path}{}", glob_marks(row)));
            } else if row.get("lines").is_some() {
                out.push(format!("{AT_FILE}{path}"));
                matching_lines(row, &mut out);
            } else {
                out.push(format!(
                    "{AT_FILE}{path} ({}){}",
                    n(row, "match_count"),
                    path_cut(row)
                ));
            }
        }
    }
    Some(out)
}

/// The lines of a `matches` row, and what is left out of them.
fn matching_lines(row: &Value, out: &mut Lines) {
    let gaps = !rows(&row["context"]).is_empty();
    let mut prev: Option<u64> = None;
    for (no, hit, text) in merged_lines(row) {
        if gaps && prev.is_some_and(|p| no > p + 1) {
            out.push(AT_LINE_GAP.to_string());
        }
        prev = Some(no);
        let sep = if hit { ':' } else { '-' };
        out.quote(&format!("{AT_LINE}{no}{sep} "), text);
    }
    if n(row, "context_cut_lines") > 0 {
        out.push(format!(
            "{AT_LINE_NOTE}{} context lines cut at {LINE_CUT_NOTE}",
            n(row, "context_cut_lines")
        ));
    }
    if let Some(why) = row["context_cut"].as_str() {
        out.push(format!(
            "{AT_LINE_NOTE}context stops here ({why}): this file and the files after it have none"
        ));
    }
    if n(row, "lines_omitted") > 0 {
        out.push(format!(
            "{AT_LINE_NOTE}{} more matching lines",
            n(row, "lines_omitted")
        ));
    }
    if n(row, "cut_lines") > 0 {
        out.push(format!(
            "{AT_LINE_NOTE}{} of these lines cut at {LINE_CUT_NOTE}",
            n(row, "cut_lines")
        ));
    }
    if row["text_lossy"] == json!(true) {
        out.push(format!("{AT_LINE_NOTE}in these lines, {LOSSY_NOTE}"));
    }
    if row["path_cut"] == json!(true) {
        out.push(format!(
            "{AT_LINE_NOTE}path cut: the file's path is longer than shown"
        ));
    }
}

/// Does the answer name a way on to more of it?
fn more_follows(env: &Value) -> bool {
    let r = &env["results"];
    [
        env.get("cursor"),
        r.get("cursor"),
        r.get("next_offset"),
        r.get("next_after"),
    ]
    .into_iter()
    .flatten()
    .any(|v| !v.is_null())
}

/// How whole the answer says it is. Only `complete: true` with nothing
/// skipped and nothing to follow is `complete`; an answer that does not say
/// it is complete is not.
fn verdict(env: &Value) -> String {
    if env["complete"] == json!(true) {
        return if more_follows(env) {
            "page complete, more follows".into()
        } else if !rows(&env["skipped"]).is_empty() || !env["skipped_hint"].is_null() {
            "complete for searchable content".into()
        } else {
            "complete".into()
        };
    }
    let why = &env["truncation_reason"];
    if why.is_null() {
        return "incomplete (see skipped)".into();
    }
    let also = rows(&why["also"]).iter().filter_map(Value::as_str);
    let cuts: Vec<&str> = std::iter::once(s(why, "kind")).chain(also).collect();
    format!("incomplete ({})", cuts.join(" + "))
}

/// Most bytes of the caller's own strings in the status line.
const MAX_ASKED: usize = 120;

/// The refs the caller asked for, as one short piece of a line.
fn asked_refs(refs: &[Value]) -> String {
    let all: Vec<&str> = refs.iter().filter_map(Value::as_str).collect();
    let joined = all.join(", ");
    let shown = one_line(&joined);
    if shown.len() <= MAX_ASKED {
        return shown.into_owned();
    }
    let end = crate::tools::cut_at(&shown, MAX_ASKED);
    format!("{}… ({} patterns)", &shown[..end], refs.len())
}

/// What the call was over, from its arguments and the number of
/// repositories the envelope gives.
fn scope(args: &Value, env: &Value) -> String {
    let mut out = match env.get("scope_repos").and_then(Value::as_u64) {
        Some(n) => format!("{n} repos in scope, "),
        None => String::new(),
    };
    match args.get("refs").and_then(Value::as_array) {
        Some(refs) => out.push_str(&format!("refs {}", asked_refs(refs))),
        None if args["syntax"] == "zoekt" => out.push_str("refs and filters as in the query"),
        None => out.push_str("default branches"),
    }
    let narrowed: Vec<&str> = [("repos", "scope.repos"), ("path", "scope.path")]
        .into_iter()
        .filter(|(key, _)| !args["scope"][key].is_null())
        .map(|(_, name)| name)
        .collect();
    if !narrowed.is_empty() {
        out.push_str(&format!(", narrowed by {}", narrowed.join(" and ")));
    }
    out
}

/// What the entries of `skipped[]` come to: the files whose content is
/// never searched, and the number of the other entries.
fn not_searched(skipped: &[Value]) -> Vec<String> {
    let (files, other): (Vec<&Value>, Vec<&Value>) =
        skipped.iter().partition(|e| is_path_only(s(e, "reason")));
    let mut out = Vec::new();
    if !files.is_empty() {
        let count: Option<u64> = files.iter().map(|e| e["count"].as_u64()).sum();
        // The entries an overflow stands for may count more files.
        let least = match other.iter().any(|e| s(e, "reason") == "overflow") {
            true => "at least ",
            false => "",
        };
        let below = format!("({} skipped entries below)", files.len());
        out.push(match count {
            Some(n) => format!("{least}{n} files not content-searched {below}"),
            None => format!("files not content-searched, count unknown {below}"),
        });
    }
    if !other.is_empty() {
        out.push(format!("{} other skipped entries below", other.len()));
    }
    out
}

/// The status line of `env`, `tool`'s answer to `args`: the verdict, for
/// the tools with grouped rows what the answer is over and what it leaves
/// out, and last the hint of the cut as the envelope has it.
pub(crate) fn status(tool: &str, args: &Value, env: &Value) -> String {
    let mut out = vec![verdict(env)];
    if grouped(tool) {
        let all = rows(&env["results"]);
        let counts = tool == "search_code"
            && match all.first() {
                Some(row) => row.get("file_count").is_some(),
                None => crate::search_code::asks_for_counts(args),
            };
        let unit = if counts { "rows" } else { "files" };
        out.push(format!("{} {unit} shown", all.len()));
        out.push(scope(args, env));
        out.extend(not_searched(rows(&env["skipped"])));
        let left: u64 = all.iter().map(|r| n(r, "lines_omitted")).sum();
        if left > 0 {
            out.push(format!(
                "{left} more matching lines in these files (raise lines_per_file, null = all)"
            ));
        }
    }
    if env["complete"] != json!(true)
        && let Some(hint) = env["truncation_reason"]["hint"].as_str()
    {
        out.push(hint.to_owned());
    }
    format!("{AT_ANSWER}{}", out.join("; "))
}

/// The lines of `skipped[]`: one per reason, parameter and hint, with every
/// place it is said of. An entry without a place has a line of its own.
pub(crate) fn skipped(env: &Value) -> Vec<String> {
    let placed = |e: &Value| e["scope"].get("repo").or(e["scope"].get("ref")).is_some();
    let same = |a: &Value, b: &Value| {
        placed(a) && placed(b) && a["reason"] == b["reason"] && a["suggested"] == b["suggested"]
    };
    // The first entry of each line, and every place, which starts with its
    // space.
    let mut lines: Vec<(&Value, Vec<String>)> = Vec::new();
    for e in rows(&env["skipped"]) {
        let place = skipped_place(e);
        match lines.iter_mut().find(|(first, _)| same(first, e)) {
            Some((_, places)) => places.push(place),
            None => lines.push((e, vec![place])),
        }
    }
    let line = |(e, places): (&Value, Vec<String>)| {
        format!(
            "{AT_SKIPPED}{}{}; {}: {}",
            s(e, "reason"),
            places.join(","),
            s(&e["suggested"], "param"),
            s(&e["suggested"], "hint")
        )
    };
    lines.into_iter().map(line).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every line of the module starts with one of its own starts, or is
    /// one of the facts.
    #[test]
    fn every_line_start_is_in_the_modules_list() {
        assert_eq!(ALL.len(), 6);
        let code = include_str!("lean_text.rs");
        let code = code.split("#[cfg(test)]\nmod tests").next().unwrap();
        // What goes into the text goes in behind a constant.
        let written = regex::Regex::new(r#"out\s*\.(?:push|quote)\(\s*&?format!\(\s*"([^"]*)"#);
        let mut seen = 0;
        for c in written.unwrap().captures_iter(code) {
            // (The pieces of the status line are no lines.)
            let line = &c[1];
            if line.starts_with("{AT_") {
                seen += 1;
                continue;
            }
            let pieces = ["{} {unit} shown", "{} other skipped", "{left} more"];
            assert!(pieces.iter().any(|p| line.starts_with(p)), "{line:?}");
        }
        assert!(seen >= 11, "{seen}: the text code moved");
        // None of the words is a start of another text's lines, where it
        // would change how that text writes a name.
        for own in [AT_REPO, AT_FILE, AT_ANSWER] {
            assert!(ALL.contains(&own));
            assert!(!crate::meta::starts::ALL.contains(&own), "{own}");
        }
    }

    #[test]
    fn a_branch_is_shortened_only_where_the_short_name_finds_it() {
        for (full, want) in [
            ("refs/heads/main", "heads/main"),
            ("refs/heads/a/b", "heads/a/b"),
            ("refs/heads/refs/tags/v1", "heads/refs/tags/v1"),
            ("refs/heads/heads/x", "heads/heads/x"),
            ("refs/tags/v1", "refs/tags/v1"),
            ("refs/tags/heads/x", "refs/tags/heads/x"),
            // No argument names these.
            ("refs/heads/-x", "refs/heads/-x"),
            ("refs/heads/a..b", "refs/heads/a..b"),
            ("refs/changes/1", "refs/changes/1"),
            ("main", "main"),
            ("heads/x", "heads/x"),
            ("", ""),
        ] {
            assert_eq!(short_ref(full), want, "{full}");
        }
    }
}
