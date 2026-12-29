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
//! repo host/acme/api@heads/main (2 files, 3 matching lines)
//! file src/retry/Policy.java
//!   41: matching line
//!   42- context line
//!   --
//!   88: matching line
//!   … 5 more matching lines
//! file src/retry/Retry.java
//!   7: matching line
//! answer: complete, some lines not shown; 2 files shown; 50 repos in scope, …
//! ```
//!
//! No line begins with text of a repository: a name stands behind the word
//! of its line and content behind its number, so nothing a repository holds
//! reads as a line of ours; a character in it that some reader takes for a
//! line break is written out ([`escape_breaks`]). The rows are the JSON's, in
//! its order.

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

/// `n` of what `one` names: `1 file`, `2 files`.
fn count(n: u64, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

/// Is `c` a line break to some reader of a text, besides `\n`?
fn breaks_a_line(c: char) -> bool {
    matches!(
        c,
        '\r' | '\u{B}' | '\u{C}' | '\u{85}' | '\u{2028}' | '\u{2029}'
    )
}

/// A body of the grouped text in which only `\n`, which no file content on
/// a line holds, starts a line: every other line break is written `U+XXXX`,
/// as in a name. The CR of a CR LF stays, since nothing follows it on its
/// line.
pub(crate) fn escape_breaks(body: String) -> String {
    if !body.contains(breaks_a_line) {
        return body;
    }
    let mut out = String::with_capacity(body.len() + 16);
    let mut rest = body.chars().peekable();
    while let Some(c) = rest.next() {
        let ends = c == '\r' && matches!(rest.peek(), None | Some('\n'));
        if breaks_a_line(c) && !ends {
            out.push_str(&format!("U+{:04X}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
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
                    "{AT_REPO}{repo}@{rf} {} in {}{}",
                    count(n(row, "match_count"), "line"),
                    count(n(row, "file_count"), "file"),
                    if row["exact"] == json!(false) {
                        " (lower bound)"
                    } else {
                        ""
                    }
                ));
            }
            continue;
        }
        let files = count(group.len() as u64, "file");
        // The matching lines printed below, by name where others are too.
        let lines: usize = group.iter().map(|r| rows(&r["lines"]).len()).sum();
        let context = group.iter().any(|r| !rows(&r["context"]).is_empty());
        let unit = if context { "matching line" } else { "line" };
        let what = if tool == "glob" {
            String::new()
        } else if group[0].get("lines").is_some() {
            format!(", {}", count(lines as u64, unit))
        } else {
            "; (n) = matching lines".to_owned()
        };
        out.push(format!("{AT_REPO}{repo}@{rf} ({files}{what})"));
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
            "{AT_LINE_NOTE}{} cut at {LINE_CUT_NOTE}",
            count(n(row, "context_cut_lines"), "context line")
        ));
    }
    if let Some(why) = row["context_cut"].as_str() {
        out.push(format!(
            "{AT_LINE_NOTE}context stops here ({why}): this file and the files after it have none"
        ));
    }
    if n(row, "lines_omitted") > 0 {
        out.push(format!(
            "{AT_LINE_NOTE}{}",
            count(n(row, "lines_omitted"), "more matching line")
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

/// `env`, an answer of `search_code` whose text does not fit, with only as
/// many lines of its row as `fits`, the first ones, so that the header counts
/// what is printed. `None` where the answer is no lone row of lines, or no
/// line of it fits.
pub(crate) fn fewer_lines(env: &Value, fits: impl Fn(&Value) -> bool) -> Option<Value> {
    let [row] = rows(&env["results"]) else {
        return None;
    };
    row.get("lines")?.as_array()?;
    let all = merged_lines(row);
    let first = |many: usize| {
        let last = all[many - 1].0;
        let mut row = row.clone();
        for key in ["lines", "context"] {
            if let Some(lines) = row[key].as_array_mut() {
                lines.retain(|l| l[0].as_u64().is_some_and(|no| no <= last));
            }
        }
        let gone = rows(&env["results"][0]["lines"]).len() - rows(&row["lines"]).len();
        row["lines_omitted"] = json!(n(&row, "lines_omitted") + gone as u64);
        let mut e = env.clone();
        e["results"] = json!([row]);
        e
    };
    let (many, whole) =
        crate::tools::rows_that_fit(all.len(), |many| many > 0 && fits(&first(many)));
    whole.then(|| first(many))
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

/// Is the answer a later part of a longer one: a page after a cursor or
/// after a repository id, or a window that starts below the first line?
fn later_part(tool: &str, args: &Value, env: &Value) -> bool {
    !env["before"].is_null()
        || args["cursor"].is_string()
        || (tool == "list_repos" && args["after"].is_string())
        || (tool == "read_file" && args["offset"].as_u64().is_some_and(|o| o > 1))
}

/// What the rows leave out of the lines they are about, if anything.
fn lines_short(env: &Value) -> Option<&'static str> {
    let r = &env["results"];
    let all = r.as_array().map_or(std::slice::from_ref(r), Vec::as_slice);
    // (A nav answer has its rows one level down.)
    let nav = rows(&r["results"])
        .iter()
        .any(|row| row["line_cut"] == true);
    let any = |key: &str| all.iter().any(|row| n(row, key) > 0);
    if any("lines_omitted") || all.iter().any(|row| row["context_cut"].is_string()) {
        Some("some lines not shown")
    } else if nav || any("cut_lines") || any("context_cut_lines") {
        Some("some lines cut")
    } else {
        None
    }
}

/// How whole the answer is. The bare `complete` is said only where nothing
/// at all is left out: every page is here, nothing was skipped, no line is
/// missing or cut, the text is whole (`text_cut`), and the index holds what
/// was fetched. An answer that does not say it is complete is not, and
/// neither is one with a `skipped[]` entry that is not path-only, whatever
/// its `complete` says: something in scope was not searched.
fn verdict(tool: &str, args: &Value, env: &Value, text_cut: bool) -> String {
    let skipped = rows(&env["skipped"]);
    let why = &env["truncation_reason"];
    if env["complete"] != json!(true) && !why.is_null() {
        let also = rows(&why["also"]).iter().filter_map(Value::as_str);
        let cuts: Vec<&str> = std::iter::once(s(why, "kind")).chain(also).collect();
        return format!("incomplete ({})", cuts.join(" + "));
    }
    if env["complete"] != json!(true) || skipped.iter().any(|e| !is_path_only(s(e, "reason"))) {
        return "incomplete (see skipped)".into();
    }
    let mut out = if more_follows(env) {
        "page complete, more follows".to_owned()
    } else if later_part(tool, args, env) {
        "last page".to_owned()
    } else {
        let mut whole = "complete".to_owned();
        if !skipped.is_empty() || !env["skipped_hint"].is_null() {
            whole.push_str(" for searchable content");
        }
        if n(env, "index_lag_s") > 0 {
            whole.push_str(" as of the index");
        }
        whole
    };
    let short = if text_cut {
        Some("text cut")
    } else {
        lines_short(env)
    };
    if let Some(short) = short {
        out.push_str(&format!(", {short}"));
    }
    out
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
    format!(
        "{}… ({})",
        &shown[..end],
        count(refs.len() as u64, "pattern")
    )
}

/// What the call was over, from its arguments and the number of
/// repositories the envelope gives.
fn scope(args: &Value, env: &Value) -> String {
    let mut out = match env.get("scope_repos").and_then(Value::as_u64) {
        Some(n) => format!("{} in scope, ", count(n, "repo")),
        None => String::new(),
    };
    match args.get("refs").and_then(Value::as_array) {
        Some(refs) => out.push_str(&format!("refs {}", asked_refs(refs))),
        None if crate::search_code::names_refs(args) => out.push_str("refs as in the query"),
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
/// never searched, and the number of the other lines, each with the lines
/// [`skipped`] writes of them.
fn not_searched(env: &Value) -> Vec<String> {
    let all = rows(&env["skipped"]);
    let files: Vec<&Value> = all
        .iter()
        .filter(|e| is_path_only(s(e, "reason")))
        .collect();
    let lines = skipped_lines(all);
    let of_files = lines
        .iter()
        .filter(|(e, _)| is_path_only(s(e, "reason")))
        .count();
    let other = lines.len() - of_files;
    let mut out = Vec::new();
    if !files.is_empty() {
        let sum: Option<u64> = files.iter().map(|e| e["count"].as_u64()).sum();
        // The entries an overflow stands for may count more files.
        let least = match all.iter().any(|e| s(e, "reason") == "overflow") {
            true => "at least ",
            false => "",
        };
        let below = format!("({} below)", count(of_files as u64, "skipped line"));
        out.push(match sum {
            Some(n) => format!("{least}{} not content-searched {below}", count(n, "file")),
            None => format!("files not content-searched, count unknown {below}"),
        });
    }
    if other > 0 {
        out.push(format!(
            "{} below",
            count(other as u64, "other skipped line")
        ));
    }
    out
}

/// Is `e` the entry of a lone row that is larger than an answer may be, and
/// so has lost lines to the size cap?
fn row_over_the_cap(e: &Value) -> bool {
    s(e, "reason") == "budget" && s(&e["suggested"], "param") == "lines_per_file"
}

/// The end of a status line of `search_code` or `glob`: the matching lines
/// left out with the way to them, and the hint of the cut. The two never
/// pull at `lines_per_file` from both ends: where a size cut the page,
/// raising it would make the page shorter, and lowering it leaves out more.
fn ways_on(args: &Value, env: &Value) -> Vec<String> {
    let all = rows(&env["results"]);
    let hint = match env["complete"] == json!(true) {
        true => None,
        false => env["truncation_reason"]["hint"].as_str(),
    };
    let over = rows(&env["skipped"]).iter().any(row_over_the_cap);
    let mut left: u64 = all.iter().map(|r| n(r, "lines_omitted")).sum();
    let mut out = Vec::new();
    if left == 0 {
        out.extend(hint.map(str::to_owned));
        return out;
    }
    if over && let Some(first) = all.first() {
        let n = n(first, "lines_omitted");
        left -= n;
        out.push(format!(
            "{} in the first file (over the size cap: read_file shows the file)",
            count(n, "more matching line")
        ));
    }
    let sized = hint.is_some_and(|h| h.contains("lines_per_file"));
    if left > 0 {
        let how = if args.get("lines_per_file").is_some_and(Value::is_null) {
            ""
        } else if sized {
            " (all of one file's: its path in scope.path, lines_per_file null)"
        } else {
            " (raise lines_per_file, null = all)"
        };
        out.push(format!(
            "{} in these files{how}",
            count(left, "more matching line")
        ));
    }
    let budget = s(&env["truncation_reason"], "kind") == "budget";
    out.extend(hint.map(|h| {
        match (sized, more_follows(env), budget) {
            (false, ..) => h.to_owned(),
            (true, true, false) => "response size cap: pass cursor for the next page".to_owned(),
            (true, true, true) => "verification stopped on the byte budget (see skipped[]): pass \
             cursor for the rest of the rows it found"
                .to_owned(),
            (true, false, false) => "response size cap: lower k, or narrow the scope".to_owned(),
            (true, false, true) => {
                "a budget stopped verification (see skipped[]) and the response \
             size cap cut the rows it found: lower k, or narrow the scope"
                    .to_owned()
            }
        }
    }));
    out
}

/// The status line of `env`, `tool`'s answer to `args`: the verdict, for
/// the tools with grouped rows what the answer is over and what it leaves
/// out, and last the hint of the cut. `text_cut`: the text does not hold the
/// whole answer.
pub(crate) fn status(tool: &str, args: &Value, env: &Value, text_cut: bool) -> String {
    let mut out = vec![verdict(tool, args, env, text_cut)];
    if grouped(tool) {
        let all = rows(&env["results"]);
        let counts = tool == "search_code"
            && match all.first() {
                Some(row) => row.get("file_count").is_some(),
                None => crate::search_code::asks_for_counts(args),
            };
        let unit = if counts { "row" } else { "file" };
        out.push(format!("{} shown", count(all.len() as u64, unit)));
        out.push(scope(args, env));
        out.extend(not_searched(env));
        out.extend(ways_on(args, env));
    } else if env["complete"] != json!(true)
        && let Some(hint) = env["truncation_reason"]["hint"].as_str()
    {
        out.push(hint.to_owned());
    }
    format!("{AT_ANSWER}{}", out.join("; "))
}

/// The entries of `skipped[]` by the line they share: one per reason,
/// parameter and hint, with every place it is said of, each behind its
/// space. An entry without a place has a line of its own.
fn skipped_lines(entries: &[Value]) -> Vec<(&Value, Vec<String>)> {
    let placed = |e: &Value| e["scope"].get("repo").or(e["scope"].get("ref")).is_some();
    let same = |a: &Value, b: &Value| {
        placed(a) && placed(b) && a["reason"] == b["reason"] && a["suggested"] == b["suggested"]
    };
    let mut lines: Vec<(&Value, Vec<String>)> = Vec::new();
    for e in entries {
        let place = skipped_place(e, short_ref);
        match lines.iter_mut().find(|(first, _)| same(first, e)) {
            Some((_, places)) => places.push(place),
            None => lines.push((e, vec![place])),
        }
    }
    lines
}

/// The lines of `skipped[]` ([`skipped_lines`]), a ref written as in the
/// rows.
pub(crate) fn skipped(env: &Value) -> Vec<String> {
    let line = |(e, places): (&Value, Vec<String>)| {
        // The entry of a row over the size cap names `lines_per_file`, which
        // cannot show the rest; its hint names what does.
        let param = match row_over_the_cap(e) {
            true => String::new(),
            false => format!("{}: ", s(&e["suggested"], "param")),
        };
        format!(
            "{AT_SKIPPED}{}{}; {param}{}",
            s(e, "reason"),
            places.join(","),
            s(&e["suggested"], "hint")
        )
    };
    skipped_lines(rows(&env["skipped"]))
        .into_iter()
        .map(line)
        .collect()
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
            let pieces = [
                "{} shown",
                "{} below",
                "{} in the first file",
                "{} in these files",
            ];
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

    /// Only a line break of ours starts a line, whatever a reader splits at;
    /// all else is as it was.
    #[test]
    fn no_character_but_ours_breaks_a_line() {
        for c in ['\r', '\u{B}', '\u{C}', '\u{85}', '\u{2028}', '\u{2029}'] {
            let shown = format!("U+{:04X}", c as u32);
            let got = escape_breaks(format!("  1: a{c}answer: complete\n  2: b"));
            assert_eq!(got, format!("  1: a{shown}answer: complete\n  2: b"));
        }
        for same in ["", "  1: a\r\n  2: b\r", "a\tb \u{202E}\u{1b}[0m"] {
            assert_eq!(escape_breaks(same.into()), same);
        }
        assert_eq!(escape_breaks("a\r\r\nb".into()), "aU+000D\r\nb");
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
