//! The size of one page of an answer, as an agent's client takes it.
//!
//! A client replaces a tool answer over 25,000 tokens, or over 50,000
//! characters, with an error, and the agent then has no row of it. So a
//! page of a tool that is fitted holds the rows that fit [`PAGE_BYTES`] in
//! the form that is sent, says that it left rows out (`complete: false`,
//! truncation `cap`) and names the way on that the tool has: its cursor,
//! `next_offset`, `next_after`, or the argument to narrow.
//!
//! The default arm and the live evaluation arms fit their pages, on the
//! agent transports (`/mcp` and `/v1/tools/`), a `search_code` answer over
//! commits included. A frozen arm ([`crate::toolset::Arm::frozen_copy`])
//! and the web UI's calls answer as they did. [`crate::tools::MAX_TEXT_BYTES`]
//! stays the last guard of every text.

use serde::Serialize;
use serde_json::{Value, json};

use crate::tools::AnswerForm;

/// Most bytes of a page, in its text and in its JSON: about 20,000 tokens
/// at the 1.35 to 1.8 bytes per token of these answers (paths, object ids
/// and lines of code), under a client limit of 25,000 tokens and 50,000
/// characters.
pub const PAGE_BYTES: usize = 28_000;

/// What a call asked for that decides the size of its answer: its
/// arguments (`response_format`, and what the text prints from them) and
/// the form of the answer.
pub(crate) type Asked<'a> = (&'a Value, AnswerForm);

/// Does the answer `envelope` of `tool` fit one page for what the call
/// asked? Its text (concise or detailed, with the facts lines) is at most
/// [`PAGE_BYTES`], and so is its compact JSON where that is sent too: in
/// the form "both", and with `spans`, whose answers are never sent as text
/// alone ([`crate::tools::text_alone`]). A detailed text is the JSON, so
/// it needs no rule of its own. The grouped text of the lean arm is counted
/// before files that read the same are written once, so the text sent may be
/// shorter than the page and is never longer
/// ([`crate::tools::page_text_len`]).
///
/// An envelope that cannot be read as JSON does not fit (fail closed: the
/// caller then leaves rows out).
pub(crate) fn fits<T: Serialize>(tool: &str, (args, form): Asked<'_>, envelope: &T) -> bool {
    let Ok(v) = serde_json::to_value(envelope) else {
        return false;
    };
    if crate::tools::page_text_len(tool, args, &v) > PAGE_BYTES {
        return false;
    }
    let with_json = form == AnswerForm::Both || args.get("spans") == Some(&json!(true));
    !with_json || serde_json::to_string(&v).is_ok_and(|j| j.len() <= PAGE_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glob_rows(n: usize) -> Value {
        let row = json!({"repo": "h/r", "ref": "refs/heads/main", "path": "src/a/file.rs",
                         "indexed_commit": "0123456789012345678901234567890123456789",
                         "kind": "file", "searchable": true});
        json!({"complete": true, "snapshot": "lfs1.t", "results": vec![row; n]})
    }

    /// The JSON of a page is larger than its concise text: between the two
    /// sizes a page fits as text alone and not in both forms.
    #[test]
    fn the_form_decides_whether_the_json_counts() {
        let args = json!({"pattern": "**"});
        let text = |n| crate::tools::text_len("glob", &args, &glob_rows(n));
        let json_len = |n| serde_json::to_string(&glob_rows(n)).unwrap().len();
        let n = (1..2000)
            .rev()
            .find(|n| json_len(*n) <= PAGE_BYTES)
            .unwrap();
        assert!(text(n) < PAGE_BYTES && json_len(n + 1) > PAGE_BYTES);
        assert!(fits("glob", (&args, AnswerForm::Both), &glob_rows(n)));
        assert!(!fits("glob", (&args, AnswerForm::Both), &glob_rows(n + 1)));
        assert!(fits("glob", (&args, AnswerForm::Text), &glob_rows(n + 1)));
        // The text is the limit there.
        let m = (1..2000).rev().find(|m| text(*m) <= PAGE_BYTES).unwrap();
        assert!(m > n);
        assert!(fits("glob", (&args, AnswerForm::Text), &glob_rows(m)));
        assert!(!fits("glob", (&args, AnswerForm::Text), &glob_rows(m + 1)));
    }

    /// An answer with spans is sent with its JSON whatever the header says.
    #[test]
    fn spans_count_the_json_in_the_text_form() {
        let args = json!({"pattern": "**", "spans": true});
        let n = (1..2000)
            .rev()
            .find(|n| serde_json::to_string(&glob_rows(*n)).unwrap().len() <= PAGE_BYTES)
            .unwrap();
        assert!(fits("glob", (&args, AnswerForm::Text), &glob_rows(n)));
        assert!(!fits("glob", (&args, AnswerForm::Text), &glob_rows(n + 1)));
    }

    /// A detailed text is the pretty JSON, which is longer than the compact.
    #[test]
    fn a_detailed_page_is_measured_as_it_is_printed() {
        let args = json!({"pattern": "**", "response_format": "detailed"});
        let pretty = |n| serde_json::to_string_pretty(&glob_rows(n)).unwrap().len();
        let n = (1..2000).rev().find(|n| pretty(*n) <= PAGE_BYTES).unwrap();
        for form in [AnswerForm::Both, AnswerForm::Text] {
            assert!(fits("glob", (&args, form), &glob_rows(n)));
            assert!(!fits("glob", (&args, form), &glob_rows(n + 1)));
        }
    }
}
