//! `lfrg open`: the web UI in the user's own browser, signed in. `lfrg`
//! signs in to the server itself, over its pinned connection, and serves
//! the UI on a per-run name under `.localhost` on a loopback port, to the
//! user's own programs only.

pub mod peer;
pub mod serve;
pub mod session;

/// `s` escaped for HTML text and attribute values.
pub(crate) fn html_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}
