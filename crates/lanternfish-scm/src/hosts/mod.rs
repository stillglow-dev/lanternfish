//! Code-host adapters (design §1.1 `hosts/`).

pub mod ado;
pub mod bbcloud;
pub mod bbdc;
pub mod gerrit;
pub mod gitea;
pub mod github;
pub mod gitlab;
pub mod plain_git;

/// A JSON parse error as an error text may carry it: serde's category,
/// line and column, never its message (R116, R77 review open item 1).
/// serde's message can quote a value from the host's body (`invalid type:
/// string "<value>", expected u64`), and the text reaches the
/// `reconcile_failed` log and `schedule.last_error`.
pub(crate) fn json_error(e: &serde_json::Error) -> String {
    use serde_json::error::Category;
    let category = match e.classify() {
        Category::Io => "io",
        Category::Syntax => "syntax",
        Category::Data => "data",
        Category::Eof => "eof",
    };
    format!("{category} at line {} column {}", e.line(), e.column())
}

#[cfg(test)]
mod tests {
    use crate::http::Response;

    /// R116 (R77 review open item 1): a value from the host's body never
    /// reaches an error text. serde's message echoes it (`invalid type:
    /// string "<value>", expected u64`); every adapter's JSON error keeps
    /// only serde's category, line and column.
    const CANARY: &str = "CANARY-R116-body-value";

    fn assert_clean(what: &str, text: String) {
        assert!(!text.contains(CANARY), "{what}: {text}");
        assert!(!text.contains("invalid type"), "{what}: {text}");
    }

    #[test]
    fn json_errors_quote_nothing_from_the_body() {
        // A wrong type, an unknown variant-like value inside a struct, and
        // a syntax error right after the value.
        let bodies = [
            format!("\"{CANARY}\""),
            format!("{{\"n\": \"{CANARY}\"}}"),
            format!("[\"{CANARY}\", }}"),
        ];
        for body in &bodies {
            let r = Response {
                status: 200,
                headers: vec![],
                body: body.as_bytes().to_vec(),
            };
            let gerrit = Response {
                status: 200,
                headers: vec![],
                body: format!(")]}}'\n{body}").into_bytes(),
            };
            let errs = [
                ("ado", super::ado::parse_json::<u64>(&r, "ep").unwrap_err()),
                (
                    "bbcloud",
                    super::bbcloud::parse_json::<u64>(&r, "ep").unwrap_err(),
                ),
                (
                    "bbdc",
                    super::bbdc::parse_json::<u64>(&r, "ep").unwrap_err(),
                ),
                (
                    "gerrit",
                    super::gerrit::parse_json::<u64>(&gerrit, "ep").unwrap_err(),
                ),
                (
                    "gitea",
                    super::gitea::parse_json::<u64>(&r, "ep").unwrap_err(),
                ),
                (
                    "github",
                    super::github::parse_json::<u64>(&r, "ep").unwrap_err(),
                ),
                (
                    "gitlab",
                    super::gitlab::parse_json::<u64>(&r, "ep").unwrap_err(),
                ),
            ];
            for (host, e) in errs {
                assert_clean(host, format!("{e} {e:?}"));
                let s = e.to_string();
                assert!(s.contains("ep: bad JSON ("), "{host}: {s}");
                assert!(s.contains(" at line 1 column "), "{host}: {s}");
            }
            // The stream's event ignores unknown fields, so the object
            // body is an event without a type there; never the value.
            let e = super::gerrit::stream::parse_event(body.as_bytes()).unwrap_err();
            assert_clean("gerrit stream", e.clone());
            assert!(
                e.starts_with("bad event JSON (") || e == "event without type",
                "{e}"
            );
        }
    }
}
