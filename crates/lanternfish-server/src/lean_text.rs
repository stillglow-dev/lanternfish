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
//! its order, but for the files below that stand with an earlier one.
//!
//! **Files that read the same** ([`folds`]). Forks and branches of one
//! repository put files with one path and the same lines into one answer of
//! `search_code`. They are written once, where the first of them stands,
//! with every other place under the path:
//!
//! ```text
//! repo host/acme/api@heads/main (1 file, 1 line)
//! file src/retry/Policy.java
//!   same in 2 more: host/fork/api@heads/main, host/fork/api@heads/dev
//!   41: matching line
//! repo host/fork/api@heads/main (1 file, 1 line; 1 more file above)
//! file src/Own.java
//!   3: matching line
//! ```
//!
//! - *What is the same.* The path and the lines shown: each one's number and
//!   bytes, and how many matching lines are left out. Those themselves are not
//!   compared and may differ, so the line of the places then says `as far as
//!   shown` (`same in 2 more as far as shown: ...`), and the arm's instructions
//!   promise only the same lines shown. The bytes themselves are
//!   compared, before anything in them is written out, never a digest. A file
//!   of which the text shows less than it seems to does not fold, since what
//!   is not shown may differ: no line at all (`lines_per_file: 0`), a cut
//!   path, a cut line, bytes that are not UTF-8. Nor does the file where
//!   context stops or one after it: that they have no context says nothing of
//!   the file. `glob`'s rows and those of `mode: "files"` have no lines and
//!   stay as they are.
//! - *Every place is listed*, in the order of the rows, and each is a row of
//!   this answer: the text is made from the envelope, which holds only what
//!   the caller may see. A place whose name could be read as another or as
//!   two ([`listable`]) is in no list: its files stand for themselves.
//! - *No count reads as fewer files.* The status line counts the rows. The
//!   line of the places says how many files it stands for, and the header of
//!   a repository of which some files stand above says how many. One of
//!   which all do has no header, and what stands on both sides of it is as
//!   if it were not there: rows of one repository and ref that it alone
//!   parted (in ranked order) share a header ([`groups`]).
//! - *Only the text changes.* The page is cut by the size of the text with
//!   every file written out ([`crate::tools::page_text_len`]), so it holds
//!   the rows it would hold without this, and its cursor goes on where that
//!   one would. Files fold only where that makes the text shorter, so the
//!   text that is sent is never longer than the one that was measured.

use serde_json::{Value, json};

use crate::canon::{self, RefArg};
use crate::meta::starts::AT_SKIPPED;
use crate::meta::{LOSSY_NOTE, Lines, is_path_only, one_line};
use crate::tools::{LINE_CUT_NOTE, glob_marks, merged_lines, n, path_cut, rows, s, skipped_place};
use crate::visibility::Unavailable;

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
    AT_SAME = "  same in ",
}

/// A `no_visible_default` entry of a repository with no branch or tag.
const NO_REFS: &str = "no_visible_default (no branches or tags)";
/// A `repo_unavailable` entry of a repository its code host disabled.
const DISABLED: &str = "repo_unavailable (disabled)";

// What the reasons of `skipped[]` say of the verdict, in three lists. Every
// reason the server can emit is in exactly one (a test reads them from the
// source), as [`kind`] names it.
//
// 1. The files whose content is never searched, `meta::PATH_ONLY_REASONS`:
//    `complete for searchable content`.

/// 2. There was nothing to search, so the verdict is what it would be
///    without the entry, which is still listed: the repository has no branch
///    or tag, or its code host disabled it and serves nothing of it either.
const NOTHING_TO_SEARCH: [&str; 2] = [NO_REFS, DISABLED];

/// 3. Something was not searched, or it cannot be told: `incomplete (see
///    skipped)`. The code asks only for the other two lists, so a reason
///    that is in none is a shortfall too.
#[cfg(test)]
const SHORTFALLS: [&str; 26] = [
    // A default branch the caller may not see, where others can be named.
    "no_visible_default",
    // No clone URL: the host may well hold content.
    "repo_unavailable",
    // Refs that match the call's glob, or could.
    "refs_unnameable",
    // The entries it stands for are not known.
    "overflow",
    // Limits of the server, of the call, of a backend.
    "budget",
    "cap",
    "repo_cap",
    "backend_error",
    "tree_unavailable",
    // What the caller may see and the index does not hold, or holds late.
    "not_indexed",
    "ref_not_indexed",
    "ref_stale",
    "index_stale",
    "repo_held",
    "perm_stale",
    "setup_skipped",
    "sync_error",
    // What the caller named and nothing visible has.
    "unknown_ref",
    // Files that match and cannot be named.
    "non_utf8_path",
    // Answers of tools this arm does not list.
    "history_unavailable",
    "merge_side_history",
    "unknown_membership",
    "unresolved_version",
    "indirect_not_read",
    "indirect_not_counted",
    "no_dep_graph",
];

/// The reason of `e`, an entry of `skipped[]`, as the three lists name it.
/// Two reasons have two causes, which only the hint tells apart.
fn kind(e: &Value) -> &str {
    let hint = s(&e["suggested"], "hint");
    match s(e, "reason") {
        "no_visible_default" if hint == crate::core::NO_REFS_HINT => NO_REFS,
        "repo_unavailable" if hint == disabled_hint() => DISABLED,
        reason => reason,
    }
}

/// The hint of the `repo_unavailable` entry of a disabled repository.
fn disabled_hint() -> String {
    let e = crate::core::unavailable_skip("", Unavailable::Disabled);
    e.suggested.hint
}

/// Does `e` leave the answer short? Every kind does that is in neither of
/// the other two lists.
fn is_shortfall(e: &Value) -> bool {
    let kind = kind(e);
    !is_path_only(kind) && !NOTHING_TO_SEARCH.contains(&kind)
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

/// The characters of `text`, each with whether [`escape_breaks`] writes it
/// out: a line break besides `\n`, but for the CR of a CR LF.
fn breaks_of(text: &str) -> impl Iterator<Item = (char, bool)> + '_ {
    let mut rest = text.chars().peekable();
    std::iter::from_fn(move || {
        let c = rest.next()?;
        let ends = c == '\r' && matches!(rest.peek(), None | Some('\n'));
        Some((c, breaks_a_line(c) && !ends))
    })
}

/// What the facts say of a `read_file` body in which [`escape_breaks`] wrote
/// characters out. `text_cut`: the text may not show all of them.
pub(crate) fn written_out_note(tool: &str, env: &Value, text_cut: bool) -> Option<String> {
    if tool != "read_file" {
        return None;
    }
    let all = rows(&env["results"]["lines"]);
    let of = |l: &Value| {
        let text = l[1].as_str().unwrap_or("");
        breaks_of(text).filter(|(_, out)| *out).count() as u64
    };
    let many: u64 = all.iter().map(of).sum();
    let up_to = if text_cut { "up to " } else { "" };
    let are = if many == 1 { "is" } else { "are" };
    (many > 0).then(|| {
        format!(
            "{up_to}{} of this file's lines {are} written U+XXXX here (they break a line for \
             some readers); the JSON and response_format detailed have them as they are",
            count(many, "character")
        )
    })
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
    for (c, written_out) in breaks_of(&body) {
        if written_out {
            out.push_str(&format!("U+{:04X}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// Where a row of an answer is written.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Fold {
    /// In its own place, with these places of the later rows that read the
    /// same (none: it stands for itself).
    Here(Vec<String>),
    /// With an earlier row.
    Above,
}

/// `repo@ref` of `row`, with the ref as the text writes it.
fn holder(row: &Value) -> String {
    format!("{}@{}", s(row, "repo"), short_ref(s(row, "ref")))
}

/// Can `holder(row)` stand in a list of places and be read as that place
/// alone? The list is read by its commas and the first `@` of each place, and
/// nothing in it is written out. (A ref may hold an `@`; it comes later.)
fn listable(row: &Value) -> bool {
    let at = holder(row);
    !s(row, "repo").contains('@')
        && !at.contains(|c: char| c == ',' || c.is_whitespace())
        && one_line(&at) == at
}

/// The line under a path that names the other places of the file. `omitted`:
/// matching lines are left out of each, and nobody compared those.
fn same_in(places: &[String], omitted: bool) -> String {
    let shown = if omitted { " as far as shown" } else { "" };
    format!(
        "{AT_SAME}{} more{shown}: {}",
        places.len(),
        places.join(", ")
    )
}

/// What a header says of its `n` files that stand with earlier ones.
fn more_above(n: usize) -> String {
    match n {
        0 => String::new(),
        n => format!("; {} above", count(n as u64, "more file")),
    }
}

/// May `row` be written with another that shows the same? Only if it shows
/// lines, and those as they are, and its place can stand in a list.
fn may_fold(row: &Value) -> bool {
    !rows(&row["lines"]).is_empty()
        && row["path_cut"] != json!(true)
        && row["text_lossy"] != json!(true)
        && n(row, "cut_lines") == 0
        && n(row, "context_cut_lines") == 0
        && listable(row)
}

/// All that the text says of a row that [`may_fold`], as the row has it: its
/// path, its lines (number, is it a match, text) and the count of those left
/// out. Equal is equal to the byte, also where two texts would be written the
/// same.
type Shown<'a> = (&'a str, Vec<(u64, bool, &'a str)>, u64);

/// A `matches` row as the text writes it, from its path on.
fn file_block(row: &Value) -> Lines {
    let mut out = Lines::default();
    out.push(format!("{AT_FILE}{}", s(row, "path")));
    matching_lines(row, &mut out);
    out
}

/// Do two rows stand in one repository and ref, under one header?
fn one_place(a: &Value, b: &Value) -> bool {
    s(a, "repo") == s(b, "repo") && s(a, "ref") == s(b, "ref")
}

/// Which rows of a `search_code` answer are written with an earlier one
/// (the module comment says when). Those that read the same fold all or not
/// at all, and only where the text gets shorter: what goes is their blocks,
/// and the header of a row that is alone under it; what comes is the line of
/// their places and at most one [`more_above`] for each.
fn folds(all: &[Value]) -> Vec<Fold> {
    let mut out = vec![Fold::Here(Vec::new()); all.len()];
    let end = all
        .iter()
        .position(|r| r["context_cut"].is_string())
        .unwrap_or(all.len());
    let mut same: std::collections::BTreeMap<Shown<'_>, Vec<usize>> = Default::default();
    for (i, row) in all[..end].iter().enumerate() {
        if !may_fold(row) {
            continue;
        }
        let key = (s(row, "path"), merged_lines(row), n(row, "lines_omitted"));
        same.entry(key).or_default().push(i);
    }
    same.retain(|_, rows| rows.len() > 1);
    if same.is_empty() {
        return out;
    }
    // The number of rows in the run of each.
    let mut under = Vec::with_capacity(all.len());
    for group in all.chunk_by(one_place) {
        under.extend(std::iter::repeat_n(group.len(), group.len()));
    }
    // (A line break ends each line.)
    let size = |line: &str| line.len() + 1;
    for rows in same.into_values() {
        let (first, later) = (rows[0], &rows[1..]);
        let block = file_block(&all[first]).join();
        let places: Vec<String> = later.iter().map(|i| holder(&all[*i])).collect();
        let omitted = n(&all[first], "lines_omitted") > 0;
        let (mut goes, mut comes) = (0, size(&same_in(&places, omitted)));
        for &i in later {
            goes += size(&block);
            if under[i] == 1 {
                let header = header("search_code", &[&all[i]], 0);
                goes += size(&one_line(&header));
            } else {
                // (One more: a count that falls to none is a plural.)
                comes += size(&more_above(under[i]));
            }
        }
        if comes < goes {
            out[first] = Fold::Here(places);
            for &i in later {
                out[i] = Fold::Above;
            }
        }
    }
    out
}

/// What stands under one header: rows of one repository and ref, each with
/// the other places of its file.
struct Group<'a> {
    here: Vec<&'a Value>,
    places: Vec<&'a [String]>,
    /// How many more of its rows stand above.
    above: usize,
}

/// The groups of `all`: each run of rows of one repository and ref of which
/// any stands in its own place. Two of one repository and ref that follow
/// each other then, since all that parted them stands above, are one.
fn groups<'a>(all: &'a [Value], folded: &'a [Fold]) -> Vec<Group<'a>> {
    let mut out: Vec<Group<'_>> = Vec::new();
    let mut from = 0;
    for run in all.chunk_by(one_place) {
        let folds = &folded[from..from + run.len()];
        from += run.len();
        let (here, places): (Vec<&Value>, Vec<&[String]>) = run
            .iter()
            .zip(folds)
            .filter_map(|(row, f)| match f {
                Fold::Here(places) => Some((row, places.as_slice())),
                Fold::Above => None,
            })
            .unzip();
        if here.is_empty() {
            continue;
        }
        let above = run.len() - here.len();
        match out.last_mut() {
            Some(last) if one_place(last.here[0], here[0]) => {
                last.here.extend(here);
                last.places.extend(places);
                last.above += above;
            }
            _ => out.push(Group {
                here,
                places,
                above,
            }),
        }
    }
    out
}

/// The header of `here`, rows of one repository and ref, of which `above`
/// more stand above.
fn header(tool: &str, here: &[&Value], above: usize) -> String {
    let files = count(here.len() as u64, "file");
    // The matching lines printed below, by name where others are too.
    let lines: usize = here.iter().map(|r| rows(&r["lines"]).len()).sum();
    let context = here.iter().any(|r| !rows(&r["context"]).is_empty());
    let unit = if context { "matching line" } else { "line" };
    let what = if tool == "glob" {
        String::new()
    } else if here[0].get("lines").is_some() {
        format!(", {}", count(lines as u64, unit))
    } else {
        "; (n) = matching lines".to_owned()
    };
    format!(
        "{AT_REPO}{}@{} ({files}{what}{})",
        s(here[0], "repo"),
        short_ref(s(here[0], "ref")),
        more_above(above)
    )
}

/// The rows of `env`, an answer of `tool`; `None` for a tool whose rows are
/// its concise ones. `fold`: files that read the same are written once
/// ([`folds`]).
pub(crate) fn rows_of(tool: &str, env: &Value, fold: bool) -> Option<Lines> {
    if !grouped(tool) {
        return None;
    }
    let all = rows(&env["results"]);
    let mut out = Lines::default();
    let folded = match fold && tool == "search_code" {
        true => folds(all),
        false => vec![Fold::Here(Vec::new()); all.len()],
    };
    for Group {
        here,
        places,
        above,
    } in groups(all, &folded)
    {
        // A row of `repo_counts` is a whole ref: a line of its own.
        if here[0].get("file_count").is_some() {
            for row in here {
                out.push(format!(
                    "{AT_REPO}{}@{} {} in {}{}",
                    s(row, "repo"),
                    short_ref(s(row, "ref")),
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
        out.push(header(tool, &here, above));
        for (row, places) in here.into_iter().zip(places) {
            let path = s(row, "path");
            if tool == "glob" {
                out.push(format!("{AT_FILE}{path}{}", glob_marks(row)));
            } else if row.get("lines").is_some() {
                out.push(format!("{AT_FILE}{path}"));
                if !places.is_empty() {
                    out.push(same_in(places, n(row, "lines_omitted") > 0));
                }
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
    #[cfg(test)]
    tests::RENDERED.with(|n| n.set(n.get() + 1));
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

/// The verdict on [`roles_unknown`].
const NO_ROLES: &str =
    "cannot be given (nav unavailable, so no row has a role); call again without roles";

/// Is `env` a navigation answer from an index without navigation data? Its
/// rows are text matches, each `unparsed`.
fn no_nav(env: &Value) -> bool {
    env["results"]["nav"] == "unavailable"
}

/// Does a `roles` filter leave out occurrences whose roles nobody knows?
/// (Without nav it keeps every row or none; where the symbol does not occur
/// there is nothing to know.)
fn roles_unknown(env: &Value) -> bool {
    let r = &env["results"];
    no_nav(env)
        && !r["roles_filter"].is_null()
        && n(&r["counts"], "rows") > n(&r["counts"], "selected")
}

/// How whole the answer is. The bare `complete` is said only where nothing
/// at all is left out: every page is here, nothing was skipped, no line is
/// missing or cut, the text is whole (`text_cut`), and the index holds what
/// was fetched. An answer that does not say it is complete is not, and
/// neither is one with a shortfall in `skipped[]` ([`is_shortfall`]),
/// whatever its `complete` says: something in scope was not searched.
fn verdict(tool: &str, args: &Value, env: &Value, text_cut: bool) -> String {
    let skipped = rows(&env["skipped"]);
    if roles_unknown(env) {
        return NO_ROLES.into();
    }
    let why = &env["truncation_reason"];
    if env["complete"] != json!(true) && !why.is_null() {
        let also = rows(&why["also"]).iter().filter_map(Value::as_str);
        let cuts: Vec<&str> = std::iter::once(s(why, "kind")).chain(also).collect();
        return format!("incomplete ({})", cuts.join(" + "));
    }
    if env["complete"] != json!(true) || skipped.iter().any(is_shortfall) {
        return "incomplete (see skipped)".into();
    }
    let mut out = if more_follows(env) {
        "page complete, more follows".to_owned()
    } else if later_part(tool, args, env) {
        "last page".to_owned()
    } else {
        let mut whole = "complete".to_owned();
        let path_only = skipped.iter().any(|e| is_path_only(kind(e)));
        if path_only || !env["skipped_hint"].is_null() {
            whole.push_str(" for searchable content");
        }
        if n(env, "index_lag_s") > 0 {
            whole.push_str(" as of the index");
        }
        whole
    };
    if no_nav(env) {
        out.push_str(", text matches only");
    }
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

/// The repositories in scope that their code host disabled, which leave the
/// verdict as it is ([`NOTHING_TO_SEARCH`]): why there are no rows of them,
/// in the words of their entries.
fn disabled_repos(env: &Value) -> Option<String> {
    let all = rows(&env["skipped"]);
    let many = all.iter().filter(|e| kind(e) == DISABLED).count() as u64;
    // The entries an overflow stands for may be of more of them.
    let least = match all.iter().any(|e| s(e, "reason") == "overflow") {
        true => "at least ",
        false => "",
    };
    let why = match many {
        0 => return None,
        1 => "its code host reports it disabled",
        _ => "their code hosts report them disabled",
    };
    Some(format!(
        "{least}{} unavailable ({why})",
        count(many, "repo")
    ))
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

/// The status line of `env`, `tool`'s answer to `args`: the verdict, the
/// repositories their code host disabled ([`disabled_repos`]), for the tools
/// with grouped rows what the answer is over and what it leaves out, and last
/// the hint of the cut. `text_cut`: the text does not hold the whole answer.
pub(crate) fn status(tool: &str, args: &Value, env: &Value, text_cut: bool) -> String {
    let mut out = vec![verdict(tool, args, env, text_cut)];
    out.extend(disabled_repos(env));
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

    thread_local! {
        /// How often [`matching_lines`] was called on this thread.
        pub(super) static RENDERED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    /// The lines of a row that shares its path with no other, or not its
    /// lines, are written once. (Cutting a lone row writes it at each step.)
    #[test]
    fn a_row_that_stands_for_itself_is_written_once() {
        let row = |repo: &str, path: &str, line: &str| {
            json!({"repo": repo, "ref": "refs/heads/main", "path": path,
                   "lines": [[1, line], [2, line]]})
        };
        let times = |rows: Vec<Value>| {
            let env = json!({"results": rows});
            RENDERED.set(0);
            rows_of("search_code", &env, true).unwrap();
            RENDERED.get()
        };
        assert_eq!(times(vec![row("h/a", "p", "x")]), 1);
        let apart = [("h/a", "p", "x"), ("h/a", "q", "x"), ("h/b", "p", "y")];
        assert_eq!(times(apart.map(|(r, p, l)| row(r, p, l)).to_vec()), 3);
    }

    /// Every line of the module starts with one of its own starts, or is
    /// one of the facts.
    #[test]
    fn every_line_start_is_in_the_modules_list() {
        assert_eq!(ALL.len(), 7);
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

    /// The code of every module of the server, without its unit tests and
    /// comments, by its path under `src`.
    fn sources() -> Vec<(String, String)> {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut dirs = vec![src.clone()];
        let mut all = Vec::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let code = std::fs::read_to_string(&path).unwrap();
                    let code = code.split("#[cfg(test)]\nmod tests").next().unwrap();
                    let lines = code.lines().filter(|l| !l.trim_start().starts_with("//"));
                    let name = path.strip_prefix(&src).unwrap().to_str().unwrap();
                    all.push((name.to_owned(), lines.collect::<Vec<_>>().join("\n")));
                }
            }
        }
        all
    }

    /// The first arguments of a call, from what follows its bracket.
    fn arguments(code: &str) -> Vec<String> {
        let (mut depth, mut quoted, mut escaped) = (0, false, false);
        let mut all = vec![String::new()];
        for c in code.chars() {
            if quoted {
                quoted = escaped || c != '"';
                escaped = c == '\\' && !escaped;
            } else {
                match c {
                    '"' => quoted = true,
                    '(' | '[' | '{' => depth += 1,
                    ')' | ']' | '}' if depth == 0 => break,
                    ')' | ']' | '}' => depth -= 1,
                    ',' if depth == 0 => {
                        all.push(String::new());
                        continue;
                    }
                    _ => {}
                }
            }
            all.last_mut().unwrap().push(c);
        }
        all.iter().map(|a| a.trim().to_owned()).collect()
    }

    /// Every reason the source gives an entry of `skipped[]`.
    fn emitted() -> std::collections::BTreeSet<String> {
        // What makes an entry, or carries a reason to where one is made, and
        // the argument that is the reason.
        const MAKERS: [(&str, usize); 7] = [
            ("Skipped::new(", 0),
            ("skip_repo(", 1),
            ("repo_skip(", 1),
            ("Stop::Skip(", 0),
            ("RepoRun::Unavailable(", 0),
            ("empty_answer(", 2),
            // `read_commit`'s closure over it.
            ("skip(", 0),
        ];
        // Reasons that are no literal where the entry is made, and why the
        // lists still see them.
        const NAMED: [(&str, &str); 11] = [
            // The makers' own parameters.
            ("meta.rs", "reason"),
            ("history.rs", "reason"),
            ("history/search.rs", "reason"),
            ("history/commits.rs", "reason"),
            ("compare.rs", "reason"),
            // From `Stop::Skip`.
            ("history.rs", "r"),
            ("history/commits.rs", "r"),
            // `alt::ShortfallKind::reason`, below.
            ("alt/select.rs", "reason"),
            // Why a file is path-only: `trees::reason_name`, below.
            ("search_code.rs", "reason"),
            ("deps_union.rs", "reason"),
            ("compare.rs", "r"),
        ];
        let literal = regex::Regex::new(r#"^"([a-z0-9_]+)"$"#).unwrap();
        let field = regex::Regex::new(r"(?:^|\W)reason(?::\s*(\S+))?$").unwrap();
        let mut found = std::collections::BTreeSet::new();
        let mut take = |file: &str, given: &str| match literal.captures(given) {
            Some(c) => {
                found.insert(c[1].to_owned());
            }
            None => assert!(
                NAMED.contains(&(file, given)),
                "{file}: an entry with the reason `{given}`, which this test cannot read"
            ),
        };
        for (file, code) in sources() {
            for (maker, at) in MAKERS {
                for (i, _) in code.match_indices(maker) {
                    let before = &code[..i];
                    // (`..Skipped::new(` is one, `.skip(` is not.)
                    let word = before.ends_with(|c: char| c.is_alphanumeric() || c == '_')
                        || (before.ends_with('.') && !before.ends_with(".."));
                    if word || before.ends_with("fn ") {
                        continue;
                    }
                    let args = arguments(&code[i + maker.len()..]);
                    // A pattern that takes whatever is there.
                    if !["..", "_"].contains(&args[at.min(args.len() - 1)].as_str()) {
                        take(&file, &args[at]);
                    }
                }
            }
            for (i, open) in code.match_indices("Skipped {") {
                let before = code[..i].trim_end();
                let is_type = ["struct", "impl", "->", "for"];
                let word = before.len() == i && before.ends_with(char::is_alphanumeric);
                if word || is_type.iter().any(|t| before.ends_with(t)) {
                    continue;
                }
                let fields = arguments(&code[i + open.len()..]);
                match fields.iter().find_map(|f| field.captures(f)) {
                    Some(c) => take(&file, c.get(1).map_or("reason", |m| m.as_str())),
                    // The rest of it is a maker's.
                    None => assert!(
                        fields.iter().any(|f| f.starts_with("..Skipped::new(")),
                        "{file}: {fields:?}"
                    ),
                }
            }
        }
        use crate::alt::ShortfallKind as Alt;
        use lanternfish_core::SkipReason as File;
        // (A new variant does not compile until it is named here.)
        let alt = every_variant![Alt: Budget, RefNotIndexed, NotIndexed, BackendError];
        let files = every_variant![
            File: Submodule, Symlink, UnsupportedMode, NonUtf8Path, TooLarge, Binary, LfsPointer,
            Excluded
        ];
        found.extend(alt.map(|k| k.reason().to_owned()));
        found.extend(files.map(|r| crate::trees::reason_name(r).to_owned()));
        // A file nobody read (`trees`).
        found.insert("unclassified".to_owned());
        found
    }

    /// Every reason the server can emit is in exactly one of the three
    /// lists, and the lists hold no other. A new one is a decision: is there
    /// something it leaves unsearched?
    #[test]
    fn every_skipped_reason_is_in_exactly_one_list() {
        let mut want = emitted();
        // The two reasons with two causes are two kinds each.
        want.extend(NOTHING_TO_SEARCH.map(str::to_owned));
        let path_only = crate::meta::PATH_ONLY_REASONS;
        let lists = [&path_only[..], &NOTHING_TO_SEARCH, &SHORTFALLS];
        for reason in &want {
            let many = lists.iter().flat_map(|l| l.iter());
            let many = many.filter(|r| *r == reason).count();
            assert_eq!(many, 1, "{reason} is in {many} of the lists");
        }
        for listed in lists.iter().flat_map(|l| l.iter()) {
            assert!(want.contains(*listed), "nothing emits {listed}");
        }
    }

    /// The verdict each list gives, and the two causes of one reason.
    #[test]
    fn an_entry_is_of_the_list_its_cause_says() {
        let entry = |e: &crate::meta::Skipped| serde_json::to_value(e).unwrap();
        let of = |reason: &'static str, hint: &str| {
            let at = crate::meta::SkipScope::default();
            entry(&crate::meta::Skipped::new(reason, at, "refs", hint.into()))
        };
        let gone = |why| entry(&crate::core::unavailable_skip("h/a", why));
        let hosts = every_variant![Unavailable: Disabled, NoCloneUrl].map(|why| match why {
            Unavailable::Disabled => (gone(why), DISABLED, false),
            Unavailable::NoCloneUrl => (gone(why), "repo_unavailable", true),
        });
        for (e, is, short) in [
            (
                of("no_visible_default", crate::core::NO_REFS_HINT),
                NO_REFS,
                false,
            ),
            (
                of("no_visible_default", "pass refs: one of x"),
                "no_visible_default",
                true,
            ),
        ]
        .into_iter()
        .chain(hosts)
        {
            assert_eq!((kind(&e), is_shortfall(&e)), (is, short), "{e}");
        }
        for r in crate::meta::PATH_ONLY_REASONS {
            assert!(!is_shortfall(&of(r, "h")), "{r}");
        }
        for r in SHORTFALLS.into_iter().chain(["unheard_of", ""]) {
            assert!(is_shortfall(&json!({"reason": r})), "{r}");
        }
        assert!(is_shortfall(&json!({})));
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
