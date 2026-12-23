//! Output (design §5): rg's text forms with a repository prefix, and rg's
//! JSON Lines messages with `lanternfish` extension objects. Every server
//! string goes through the [`Escaper`] first; the client's own colours are
//! added around escaped text only.

use std::io::Write;

use serde_json::{Value, json};

use crate::escape::{Colors, Escaper, MATCH_COLORS};
use crate::jsonw;

const PATH_COLOR: &str = "\x1b[35m";
const LINE_COLOR: &str = "\x1b[32m";
const RESET: &str = "\x1b[0m";

/// One printed line: number, text, and `Some(spans)` for a matching line
/// (`None` for context).
type Line = (u64, String, Option<Vec<(usize, usize)>>);

/// `--json` forms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum JsonForm {
    Rg,
    Envelope,
}

/// What the rows are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowKind {
    Matches,
    Files,
    Count,
    RepoCounts,
    ListFiles,
}

/// How to print.
#[derive(Debug, Clone)]
pub(crate) struct Style {
    pub esc: Escaper,
    pub color: bool,
    pub heading: bool,
    pub line_numbers: bool,
    pub null: bool,
    pub only_matching: bool,
    pub column: bool,
    pub vimgrep: bool,
    pub refs_on: bool,
    pub before: usize,
    pub after: usize,
    pub json: Option<JsonForm>,
    pub kind: RowKind,
    pub word_trim: Option<regex::Regex>,
}

/// Prints pages of rows; keeps the counts `--json`'s summary and the notes
/// need.
#[derive(Debug, Clone)]
pub(crate) struct Printer {
    s: Style,
    groups: u64,
    matched_lines: u64,
    matches: u64,
    files_with_match: u64,
    cut_lines: u64,
    /// Text printed from a row the server marked `text_lossy` holds U+FFFD.
    text_lossy: bool,
    context_cut: Option<String>,
}

impl Printer {
    pub fn new(s: Style) -> Self {
        Printer {
            s,
            groups: 0,
            matched_lines: 0,
            matches: 0,
            files_with_match: 0,
            cut_lines: 0,
            text_lossy: false,
            context_cut: None,
        }
    }

    /// `--json=envelope`: pages are printed whole.
    pub fn envelope(&self) -> bool {
        self.s.json == Some(JsonForm::Envelope)
    }

    fn colors(&self) -> Option<&'static Colors> {
        self.s.color.then_some(&MATCH_COLORS)
    }

    /// The raw (unescaped) prefix of a row: `REPO/PATH`, or
    /// `REPO@REF:PATH` when refs were asked for.
    fn raw_prefix(&self, row: &Value) -> String {
        let repo = row["repo"].as_str().unwrap_or("");
        let path = row["path"].as_str().unwrap_or("");
        if self.s.refs_on {
            format!("{repo}@{}:{path}", row["ref"].as_str().unwrap_or(""))
        } else {
            format!("{repo}/{path}")
        }
    }

    fn prefix(&self, row: &Value) -> String {
        let p = self.s.esc.text(&self.raw_prefix(row));
        if self.s.color {
            format!("{PATH_COLOR}{p}{RESET}")
        } else {
            p
        }
    }

    fn num(&self, n: u64) -> String {
        if self.s.color {
            format!("{LINE_COLOR}{n}{RESET}")
        } else {
            n.to_string()
        }
    }

    /// Print one page: `rows` are the page's rows the filters kept (an
    /// envelope's `results` are exactly these).
    pub fn page(&mut self, page: &Value, rows: &[&Value], w: &mut Vec<u8>) {
        if self.s.json == Some(JsonForm::Envelope) {
            self.text_lossy |= rows.iter().any(|r| altered_text(r));
            let _ = writeln!(w, "{}", jsonw::to_string(page));
            return;
        }
        for row in rows {
            self.cut_lines += row["cut_lines"].as_u64().unwrap_or(0)
                + row["context_cut_lines"].as_u64().unwrap_or(0);
            if let Some(c) = row["context_cut"].as_str() {
                self.context_cut.get_or_insert_with(|| c.to_string());
            }
            match self.s.kind {
                RowKind::Matches => self.matches_row(row, w),
                RowKind::Files | RowKind::ListFiles => {
                    let p = self.prefix(row);
                    let end = if self.s.null { "\0" } else { "\n" };
                    let _ = write!(w, "{p}{end}");
                }
                RowKind::Count => {
                    let p = self.prefix(row);
                    let sep = if self.s.null { "\0" } else { ":" };
                    let _ = writeln!(w, "{p}{sep}{}", row["match_count"].as_u64().unwrap_or(0));
                }
                RowKind::RepoCounts => {
                    let raw = format!(
                        "{}@{}",
                        row["repo"].as_str().unwrap_or(""),
                        row["ref"].as_str().unwrap_or("")
                    );
                    let mut p = self.s.esc.text(&raw);
                    if self.s.color {
                        p = format!("{PATH_COLOR}{p}{RESET}");
                    }
                    let approx = if row["exact"] == json!(false) {
                        "~"
                    } else {
                        ""
                    };
                    let _ = writeln!(
                        w,
                        "{p}:{approx}{}",
                        row["match_count"].as_u64().unwrap_or(0)
                    );
                }
            }
        }
    }

    /// The spans to show. Under `-w` they are found again on the line,
    /// as rg 16 finds them: `(?:^|\W)(P)(?:\W|$)`, group 1, the next
    /// search starting where group 1 ended (so `foo foo` has two). The
    /// server's spans are wider (they include the separators) and stop
    /// short of a second word that shares one. Display only: the server
    /// selected the line. Should the client's regex find nothing, the
    /// server's spans are shown with a separator trimmed off each end.
    fn spans(&self, text: &str, raw: &[(usize, usize)]) -> Vec<(usize, usize)> {
        let Some(rx) = &self.s.word_trim else {
            return raw.to_vec();
        };
        let mut found = Vec::new();
        let mut at = 0;
        while at <= text.len() {
            let Some(g) = rx.captures_at(text, at).and_then(|c| c.get(1)) else {
                break;
            };
            if g.start() < g.end() {
                found.push((g.start(), g.end()));
                at = g.end();
            } else {
                // An empty word: step past one character.
                at = g.end() + text[g.end()..].chars().next().map_or(1, char::len_utf8);
            }
        }
        if !found.is_empty() {
            return found;
        }
        raw.iter()
            .map(|&(s, e)| {
                let (s, e) = (s.min(text.len()), e.min(text.len()));
                let first = text[s..e].chars().next().map_or(0, char::len_utf8);
                let last = text[s..e].chars().next_back().map_or(0, char::len_utf8);
                let (a, b) = (s + first, e.saturating_sub(last));
                if a < b && text.is_char_boundary(a) && text.is_char_boundary(b) {
                    (a, b)
                } else {
                    (s, e)
                }
            })
            .collect()
    }

    fn matches_row(&mut self, row: &Value, w: &mut Vec<u8>) {
        let lines: Vec<(u64, String)> = row["lines"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|l| Some((l[0].as_u64()?, l[1].as_str()?.to_string())))
            .collect();
        let spans: Vec<Vec<(usize, usize)>> = row["spans"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|l| {
                l.as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|s| Some((s[0].as_u64()? as usize, s[1].as_u64()? as usize)))
                    .collect()
            })
            .collect();
        let match_set: std::collections::BTreeSet<u64> = lines.iter().map(|(n, _)| *n).collect();
        let (before, after) = (self.s.before as u64, self.s.after as u64);
        // Each line: (number, text, Some(spans) for a match, None for context).
        let mut all: Vec<Line> = lines
            .iter()
            .enumerate()
            .map(|(i, (n, t))| {
                let sp = spans.get(i).map(|s| self.spans(t, s)).unwrap_or_default();
                (*n, t.clone(), Some(sp))
            })
            .collect();
        for c in row["context"].as_array().into_iter().flatten() {
            let (Some(n), Some(t)) = (c[0].as_u64(), c[1].as_str()) else {
                continue;
            };
            let near = match_set
                .iter()
                .any(|&m| (n < m && m - n <= before) || (n > m && n - m <= after));
            if near {
                all.push((n, t.to_string(), None));
            }
        }
        all.sort_by_key(|l| l.0);
        self.files_with_match += 1;
        self.matched_lines += lines.len() as u64;
        self.matches += spans.iter().map(|s| s.len().max(1) as u64).sum::<u64>();

        // The server marks a row for every line it sent; what is noted is
        // the text printed here.
        let marked = row["text_lossy"] == true;
        let altered = |t: &str| marked && t.contains(char::REPLACEMENT_CHARACTER);
        if self.s.json == Some(JsonForm::Rg) {
            self.text_lossy |= all.iter().any(|l| altered(&l.1));
            self.json_row(row, &all, w);
            return;
        }
        let context_on = before > 0 || after > 0;
        let prefix = self.prefix(row);
        if self.s.heading {
            if self.groups > 0 {
                let _ = writeln!(w);
            }
            let end = if self.s.null { "\0" } else { "\n" };
            let _ = write!(w, "{prefix}{end}");
        } else if context_on && self.groups > 0 {
            let _ = writeln!(w, "--");
        }
        self.groups += 1;
        let mut prev: Option<u64> = None;
        for (n, text, sp) in &all {
            if context_on && prev.is_some_and(|p| *n > p.saturating_add(1)) {
                let _ = writeln!(w, "--");
            }
            prev = Some(*n);
            let is_match = sp.is_some();
            let sep = if is_match { ":" } else { "-" };
            let lead = |me: &Self, col: Option<usize>| -> String {
                let mut s = String::new();
                if !me.s.heading {
                    s.push_str(&prefix);
                    s.push_str(if me.s.null { "\0" } else { sep });
                }
                if me.s.line_numbers {
                    s.push_str(&me.num(*n));
                    s.push_str(sep);
                }
                if let Some(c) = col {
                    s.push_str(&me.num(c as u64));
                    s.push_str(sep);
                }
                s
            };
            let spans = sp.clone().unwrap_or_default();
            if is_match && (self.s.only_matching || self.s.vimgrep) && !spans.is_empty() {
                for &(a, b) in &spans {
                    let (a, b) = (a.min(text.len()), b.min(text.len()));
                    let col = (self.s.column || self.s.vimgrep).then_some(a + 1);
                    let body = if self.s.only_matching {
                        let piece = &text[a..b];
                        self.text_lossy |= altered(piece);
                        let full = [(0, piece.len())];
                        self.s.esc.line(piece, &full, self.colors())
                    } else {
                        self.text_lossy |= altered(text);
                        self.s.esc.line(text, &[(a, b)], self.colors())
                    };
                    let _ = writeln!(w, "{}{body}", lead(self, col));
                }
                continue;
            }
            let col = (self.s.column && is_match).then(|| spans.first().map_or(1, |s| s.0 + 1));
            self.text_lossy |= altered(text);
            let body = self.s.esc.line(text, &spans, self.colors());
            let _ = writeln!(w, "{}{body}", lead(self, col));
        }
    }

    fn json_row(&self, row: &Value, all: &[Line], w: &mut Vec<u8>) {
        let path = json!({"text": self.raw_prefix(row)});
        let ext = json!({
            "repo": row["repo"],
            "ref": row["ref"],
            "path": row["path"],
            "indexed_commit": row["indexed_commit"],
        });
        let begin = json!({"type": "begin", "data": {"path": path, "lanternfish": ext}});
        let _ = writeln!(w, "{}", jsonw::to_string(&begin));
        let mut nmatch = 0u64;
        let mut nlines = 0u64;
        for (n, text, sp) in all {
            let line = format!("{text}\n");
            let (kind, subs) = match sp {
                Some(sp) => {
                    nlines += 1;
                    nmatch += sp.len() as u64;
                    let subs: Vec<Value> = sp
                        .iter()
                        .map(|&(a, b)| {
                            let (a, b) = (a.min(text.len()), b.min(text.len()));
                            json!({"match": {"text": &text[a..b]}, "start": a, "end": b})
                        })
                        .collect();
                    ("match", subs)
                }
                None => ("context", Vec::new()),
            };
            let m = json!({"type": kind, "data": {
                "path": path,
                "lines": {"text": line},
                "line_number": n,
                "absolute_offset": null,
                "submatches": subs,
            }});
            let _ = writeln!(w, "{}", jsonw::to_string(&m));
        }
        let end = json!({"type": "end", "data": {
            "path": path,
            "binary_offset": null,
            "stats": stats(1, 1, nlines, nmatch),
        }});
        let _ = writeln!(w, "{}", jsonw::to_string(&end));
    }

    /// After the last page: `--json`'s summary.
    pub fn finish(
        &self,
        last: &Value,
        complete_answer_incomplete: bool,
        skipped: &[Value],
        w: &mut Vec<u8>,
    ) {
        if self.s.json != Some(JsonForm::Rg) {
            return;
        }
        let summary = json!({"type": "summary", "data": {
            "elapsed_total": {"secs": 0, "nanos": 0, "human": "0s"},
            "stats": stats(self.files_with_match, self.files_with_match, self.matched_lines, self.matches),
            "lanternfish": {
                "complete": !complete_answer_incomplete,
                "truncation_reason": last["truncation_reason"],
                "skipped": skipped,
                "snapshot": last["snapshot"],
                "generation": last["generation"],
                "index_lag_s": last["index_lag_s"],
                "perm_as_of": last["perm_as_of"],
                "perm_staleness_s": last["perm_staleness_s"],
            },
        }});
        let _ = writeln!(w, "{}", jsonw::to_string(&summary));
    }

    /// Notes for stderr (already free of server text except fixed words).
    pub fn notes(&self) -> Vec<String> {
        let mut n = Vec::new();
        if self.cut_lines > 0 {
            n.push(format!(
                "note: {} lines shown were cut at the server's line length limit",
                self.cut_lines
            ));
        }
        if self.text_lossy {
            n.push(
                "note: some files shown hold bytes that are not valid UTF-8, shown as U+FFFD; \
                 a search for the copied text does not find them"
                    .to_string(),
            );
        }
        if let Some(c) = &self.context_cut {
            let why = match c.as_str() {
                "response_size" => "response_size",
                "unreadable" => "unreadable",
                "deadline" => "deadline",
                _ => "other",
            };
            n.push(format!("note: context lines stop early ({why})"));
        }
        n
    }
}

/// Whether a row the server marked `text_lossy` holds U+FFFD in any line it
/// carries, matching or context.
fn altered_text(row: &Value) -> bool {
    row["text_lossy"] == true
        && ["lines", "context"]
            .iter()
            .filter_map(|k| row[*k].as_array())
            .flatten()
            .filter_map(|l| l[1].as_str())
            .any(|t| t.contains(char::REPLACEMENT_CHARACTER))
}

fn stats(searches: u64, with_match: u64, lines: u64, matches: u64) -> Value {
    json!({
        "elapsed": {"secs": 0, "nanos": 0, "human": "0s"},
        "searches": searches,
        "searches_with_match": with_match,
        "bytes_searched": 0,
        "bytes_printed": 0,
        "matched_lines": lines,
        "matches": matches,
    })
}
