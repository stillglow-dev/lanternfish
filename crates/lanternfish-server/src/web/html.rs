//! The page writer (design `web-ui.md` §6.1) and the page frame.
//!
//! [`Html`] owns the output buffer and has five ways in:
//! - [`Html::text`] escapes `& < > " '` and renders control,
//!   bidirectional and two invisible characters as marked placeholders;
//! - [`Html::plain`] is `text` for places that cannot hold markup, such as
//!   `<title>`: escaped the same way, placeholders as plain `U+XXXX`;
//! - [`Html::attr`] writes ` name="value"` with the value escaped the same
//!   way (placeholders as plain text: an attribute cannot hold markup);
//! - [`Html::value`] is `attr` for values a form submits back: the
//!   characters `attr` would mark go out as character references, so the
//!   browser submits the real value;
//! - [`Html::raw`] takes only a `&'static str`, so markup can only be a
//!   compile-time constant of this crate.
//!
//! A runtime `String` cannot reach `raw`, so "forgot to escape" does not
//! compile.

use std::fmt::Write as _;

/// The HTML writer.
#[derive(Debug, Default)]
pub struct Html {
    buf: String,
}

/// Is `c` a bidirectional control or mark (U+202A–U+202E, U+2066–U+2069,
/// U+200E, U+200F, U+061C)?
pub fn is_bidi(c: char) -> bool {
    matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}')
}

/// Is `c` shown as a placeholder: a C0 or C1 control other than tab, DEL,
/// a bidirectional control or mark, or one of two invisible characters,
/// U+200B (zero width space) and U+2060 (word joiner)? A name that holds
/// one of these looks the same as the name without it.
///
/// Not marked: U+200C and U+200D, which Persian text and emoji need, and
/// U+FEFF, which starts many files.
pub fn is_placeholder(c: char) -> bool {
    (c.is_control() && c != '\t') || is_bidi(c) || matches!(c, '\u{200B}' | '\u{2060}')
}

fn escape_char(out: &mut String, c: char) {
    match c {
        '&' => out.push_str("&amp;"),
        '<' => out.push_str("&lt;"),
        '>' => out.push_str("&gt;"),
        '"' => out.push_str("&quot;"),
        '\'' => out.push_str("&#39;"),
        c => out.push(c),
    }
}

impl Html {
    /// An empty writer.
    pub fn new() -> Self {
        Html {
            buf: String::with_capacity(8 << 10),
        }
    }

    /// Constant markup.
    pub fn raw(&mut self, s: &'static str) -> &mut Self {
        self.buf.push_str(s);
        self
    }

    /// Untrusted text, escaped. Characters [`is_placeholder`] names become
    /// `<span class="ph">U+XXXX</span>`, so content can neither reorder nor
    /// hide what a reader sees.
    pub fn text(&mut self, s: &str) -> &mut Self {
        for c in s.chars() {
            if is_placeholder(c) {
                let _ = write!(self.buf, "<span class=\"ph\">U+{:04X}</span>", c as u32);
            } else {
                escape_char(&mut self.buf, c);
            }
        }
        self
    }

    /// Escape each line of preformatted text, preserving its line feeds.
    pub(super) fn preformatted(&mut self, value: &str) -> &mut Self {
        for (i, line) in value.split('\n').enumerate() {
            if i > 0 {
                self.raw("\n");
            }
            self.text(line);
        }
        self
    }

    /// Untrusted text with decoration: each `(start, end, open)` byte range
    /// of `s` is wrapped in the constant markup `open` … `close`, and every
    /// segment goes through [`Html::text`]. Spans are computed on the raw
    /// text, so the placeholders [`Html::text`] writes never shift them.
    /// Spans must be sorted, disjoint, non-empty and on character
    /// boundaries; one that is not is dropped (decoration only: the text is
    /// written in full either way).
    pub fn text_spans(
        &mut self,
        s: &str,
        spans: &[(usize, usize, &'static str)],
        close: &'static str,
    ) -> &mut Self {
        let mut at = 0;
        for &(a, b, open) in spans {
            if a < at || a >= b || b > s.len() || !s.is_char_boundary(a) || !s.is_char_boundary(b) {
                continue;
            }
            self.text(&s[at..a]);
            self.raw(open).text(&s[a..b]).raw(close);
            at = b;
        }
        self.text(&s[at..])
    }

    /// A number (no escaping needed).
    pub fn num(&mut self, n: u64) -> &mut Self {
        let _ = write!(self.buf, "{n}");
        self
    }

    /// Untrusted text for a place that cannot hold markup (`<title>`, an
    /// attribute value): escaped, placeholders as plain `U+XXXX`.
    pub fn plain(&mut self, s: &str) -> &mut Self {
        for c in s.chars() {
            if is_placeholder(c) {
                let _ = write!(self.buf, "U+{:04X}", c as u32);
            } else {
                escape_char(&mut self.buf, c);
            }
        }
        self
    }

    /// ` name="value"`, the value escaped; placeholders as plain
    /// `U+XXXX` text.
    pub fn attr(&mut self, name: &'static str, value: &str) -> &mut Self {
        self.buf.push(' ');
        self.buf.push_str(name);
        self.buf.push_str("=\"");
        self.plain(value);
        self.buf.push('"');
        self
    }

    /// ` name="value"` for a value a form submits back (`<input value>`,
    /// `<option value>`): escaped, but every character survives the
    /// browser's parse, so the form sends exactly the name it was given.
    /// C1 controls are written as themselves (a character reference in
    /// 0x80–0x9F is remapped to windows-1252 by the parser); other
    /// placeholder characters as hexadecimal character references, which
    /// decode to the same character and keep the page source free of raw
    /// bidirectional controls. NUL cannot be carried by HTML at all; canon
    /// refuses it in repo ids, refs and paths.
    pub fn value(&mut self, name: &'static str, value: &str) -> &mut Self {
        self.buf.push(' ');
        self.buf.push_str(name);
        self.buf.push_str("=\"");
        for c in value.chars() {
            if is_placeholder(c) && !('\u{80}'..='\u{9F}').contains(&c) {
                let _ = write!(self.buf, "&#x{:X};", c as u32);
            } else {
                escape_char(&mut self.buf, c);
            }
        }
        self.buf.push('"');
        self
    }

    /// Bytes written so far.
    pub fn written(&self) -> usize {
        self.buf.len()
    }

    /// The page.
    pub fn finish(self) -> String {
        self.buf
    }
}

/// What the frame shows around a page body.
#[derive(Debug, Default)]
pub struct Frame<'a> {
    /// The `<title>` (written with [`Html::plain`]).
    pub title: &'a str,
    /// The signed-in principal's display name and the masked CSRF token
    /// for the sign-out form; `None` when signed out.
    pub signed_in: Option<(&'a str, &'a str)>,
    /// The query box's value (`None`: no query box, as on sign-in pages).
    pub query: Option<&'a str>,
    /// The refs box's values.
    pub refs: &'a [String],
    /// The section the page belongs to, marked `aria-current` in the
    /// navigation (signed-in pages only).
    pub section: Section,
    /// A search scope carried by the query box's form (design §15.5): the
    /// repository and the directory (`""`: the whole repository), shown as
    /// a label with a link that drops it, and sent as hidden fields.
    pub scope: Option<Scope<'a>>,
}

/// A search scope (design §15.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scope<'a> {
    /// Repo id.
    pub repo: &'a str,
    /// Directory under it, `""` for the whole repository.
    pub dir: &'a str,
    /// The page's URL without the scope (the label's "×" link).
    pub drop_url: &'a str,
}

/// The scope label: `in <repo>[/<dir>/]` and a link that drops it.
pub fn scope_chip(h: &mut Html, s: &Scope<'_>) {
    // One line, cut with an ellipsis when narrow; the whole scope is the
    // title.
    let full = if s.dir.is_empty() {
        s.repo.to_string()
    } else {
        format!("{}/{}/", s.repo, s.dir)
    };
    h.raw("<span class=\"chip\">in <span class=\"chip-name\"")
        .attr("title", &full)
        .raw(">")
        .text(&full);
    h.raw("</span><a class=\"chip-x\"")
        .attr("href", s.drop_url)
        .raw(" title=\"search everywhere\" aria-label=\"search everywhere\">×</a></span>")
        .raw("<input type=\"hidden\" name=\"repo\"")
        .value("value", s.repo)
        .raw(">");
    if !s.dir.is_empty() {
        h.raw("<input type=\"hidden\" name=\"dir\"")
            .value("value", s.dir)
            .raw(">");
    }
}

/// A navigation section (design §15.2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Section {
    /// None marked.
    #[default]
    None,
    /// Search.
    Search,
    /// The repository list and directory views.
    Repos,
    /// The file finder (design §17.2).
    Find,
}

/// The embedded asset paths a page links to.
#[derive(Debug, Clone)]
pub struct AssetPaths {
    /// `/assets/<hash>/app.css`.
    pub css: String,
    /// `/assets/<hash>/app.js`.
    pub js: String,
    /// `/assets/<hash>/icon.svg`.
    pub icon: String,
}

/// Open a page: doctype, head, header (query box, principal, sign-out) and
/// `<main>`. Close it with [`close`].
pub fn open(h: &mut Html, f: &Frame<'_>, assets: &AssetPaths) {
    h.raw("<!DOCTYPE html>\n<html lang=\"en\"><head><meta charset=\"utf-8\">")
        .raw("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">")
        .raw("<meta name=\"color-scheme\" content=\"light dark\">")
        .raw("<meta name=\"referrer\" content=\"same-origin\"><title>")
        .plain(f.title)
        .raw(" · lanternfish</title><link rel=\"icon\" type=\"image/svg+xml\"")
        .attr("href", &assets.icon)
        .raw("><link rel=\"stylesheet\"")
        .attr("href", &assets.css)
        .raw("><script defer")
        .attr("src", &assets.js)
        .raw("></script></head>");
    // A page with neither a principal nor a query box (sign-in, signed
    // out, the fixed error pages) is laid out as a single centred panel.
    h.raw(if f.signed_in.is_none() && f.query.is_none() {
        "<body class=\"bare\">"
    } else {
        "<body>"
    });
    h.raw("<a class=\"skip\" href=\"#main\">Skip to main content</a><header class=\"top\"><div class=\"top-in\">")
        .raw("<a class=\"brand\" href=\"/search\"><img class=\"mark\"")
        .attr("src", &assets.icon)
        .raw(" alt=\"\" width=\"20\" height=\"20\">lanternfish</a>");
    if f.signed_in.is_some() {
        h.raw("<nav class=\"nav\" aria-label=\"Sections\"><a href=\"/search\"");
        if f.section == Section::Search {
            h.raw(" aria-current=\"page\"");
        }
        h.raw(">Search</a><a href=\"/repos\"");
        if f.section == Section::Repos {
            h.raw(" aria-current=\"page\"");
        }
        h.raw(">Repositories</a><a id=\"nav-find\" href=\"/find\"");
        if f.section == Section::Find {
            h.raw(" aria-current=\"page\"");
        }
        h.raw(">Find file</a></nav>");
    }
    if let Some(q) = f.query {
        h.raw("<form class=\"qform\" method=\"get\" action=\"/search\" role=\"search\" aria-label=\"Search code\">")
            .raw("<span class=\"qbox\">")
            .raw(ICON_SEARCH)
            .raw("<label class=\"vh\" for=\"q\">Query</label>")
            .raw("<input id=\"q\" name=\"q\" type=\"search\" autocomplete=\"off\" spellcheck=\"false\" placeholder=\"Search code (press / to focus)\"")
            .value("value", q)
            .raw(">");
        if let Some(sc) = &f.scope {
            scope_chip(h, sc);
        }
        h.raw("</span><span class=\"refgrp\"><label class=\"refs\" for=\"refs\">refs</label>")
            .raw("<input id=\"refs\" name=\"refs\" type=\"text\" autocomplete=\"off\" spellcheck=\"false\" placeholder=\"default\" title=\"Refs or ref globs, one per box; blank: the default branch of each repository\"");
        // One box per `refs` value of the URL, so a resubmission keeps
        // every one of them; one empty box when there is none.
        let first = f.refs.first().map(String::as_str).unwrap_or("");
        h.value("value", first).raw(">");
        for r in f.refs.iter().skip(1) {
            h.raw("<input name=\"refs\" type=\"text\" autocomplete=\"off\" spellcheck=\"false\" aria-label=\"more refs\"")
                .value("value", r)
                .raw(">");
        }
        h.raw("</span><button type=\"submit\" class=\"primary\">Search</button></form>");
    }
    if let Some((who, csrf)) = f.signed_in {
        // A long name is cut with an ellipsis; the whole name is the title.
        h.raw("<div class=\"who\"><span class=\"principal\"")
            .attr("title", who)
            .raw(">")
            .text(who)
            .raw("</span><form method=\"post\" action=\"/logout\">")
            .raw("<input type=\"hidden\" name=\"csrf\"")
            .value("value", csrf)
            .raw("><button type=\"submit\"")
            .attr("aria-label", &format!("Sign out {who}"))
            .raw(">Sign out</button></form></div>");
    }
    h.raw("</div></header><main id=\"main\">");
}

/// The magnifier drawn in the query box (decoration: `aria-hidden`).
pub const ICON_SEARCH: &str = "<svg class=\"ico\" aria-hidden=\"true\" focusable=\"false\" viewBox=\"0 0 16 16\" width=\"16\" height=\"16\"><path fill=\"currentColor\" d=\"M10.68 11.74a6 6 0 1 1 1.06-1.06l3.04 3.04a.75.75 0 1 1-1.06 1.06ZM11.5 7a4.5 4.5 0 1 0-9 0 4.5 4.5 0 0 0 9 0Z\"></path></svg>";

/// The footer every page ends with: the single-key shortcuts and the
/// switch that turns them off (WCAG 2.1.4, design §18). It is `hidden`
/// in the HTML and shown by `app.js` on signed-in pages, so a page without
/// script has no dead button. The two buttons swap: the script hides one
/// and shows the other, and never rewrites their text.
pub const KEYS_FOOTER: &str = "<footer class=\"foot\"><p class=\"keys\" id=\"keys\" hidden>Single-key shortcuts: <kbd>/</kbd> search, <kbd>t</kbd> find a file, <kbd>l</kbd> go to line, <kbd>j</kbd> and <kbd>k</kbd> move between results, <kbd>o</kbd> open, <kbd>y</kbd> permalink. They are off while a box has focus. <button type=\"button\" class=\"keysw\" id=\"keys-off\">Turn off single-key shortcuts</button><button type=\"button\" class=\"keysw\" id=\"keys-on\" hidden>Turn on single-key shortcuts</button></p></footer>";

/// Close a page opened with [`open`].
pub fn close(h: &mut Html) {
    h.raw("</main>").raw(KEYS_FOOTER).raw("</body></html>\n");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_escapes_markup() {
        let mut h = Html::new();
        h.text("<script>\"x\" & 'y'</script>");
        assert_eq!(
            h.finish(),
            "&lt;script&gt;&quot;x&quot; &amp; &#39;y&#39;&lt;/script&gt;"
        );
    }

    /// W-L1: preformatted text keeps its line breaks and escapes every
    /// line like `text`; a newline is the only character it writes raw.
    #[test]
    fn preformatted_escapes_each_line_and_keeps_breaks() {
        let mut h = Html::new();
        h.preformatted("<script>\n\"x\"\n\u{202E}</pre>");
        assert_eq!(
            h.finish(),
            "&lt;script&gt;\n&quot;x&quot;\n<span class=\"ph\">U+202E</span>&lt;/pre&gt;"
        );
    }

    #[test]
    fn placeholders_mark_controls_and_bidi() {
        let mut h = Html::new();
        h.text("a\u{202E}b\0c\td\u{200F}");
        assert_eq!(
            h.finish(),
            "a<span class=\"ph\">U+202E</span>b<span class=\"ph\">U+0000</span>c\td<span class=\"ph\">U+200F</span>"
        );
        let mut h = Html::new();
        h.attr("title", "\u{2066}\"x\n");
        assert_eq!(h.finish(), " title=\"U+2066&quot;xU+000A\"");
    }

    #[test]
    fn placeholders_mark_two_invisible_characters() {
        let mut h = Html::new();
        h.text("lod\u{200B}ash\u{2060}");
        assert_eq!(
            h.finish(),
            "lod<span class=\"ph\">U+200B</span>ash<span class=\"ph\">U+2060</span>"
        );
        let mut h = Html::new();
        h.attr("title", "lod\u{200B}ash\u{2060}");
        assert_eq!(h.finish(), " title=\"lodU+200BashU+2060\"");
        let mut h = Html::new();
        h.value("value", "lod\u{200B}ash\u{2060}");
        assert_eq!(h.finish(), " value=\"lod&#x200B;ash&#x2060;\"");
    }

    /// Persian text and emoji need the joiners, and U+FEFF starts many
    /// files: they are written as they are.
    #[test]
    fn joiners_and_the_byte_order_mark_are_not_marked() {
        let s = "\u{FEFF}\u{0645}\u{06CC}\u{200C}\u{062E}\u{0648}\u{0627}\u{0647}\u{0645} \u{1F469}\u{200D}\u{1F4BB}";
        let mut h = Html::new();
        h.text(s);
        assert_eq!(h.finish(), s);
        let mut h = Html::new();
        h.attr("title", s);
        assert_eq!(h.finish(), format!(" title=\"{s}\""));
    }

    #[test]
    fn form_values_keep_every_character() {
        let mut h = Html::new();
        h.value("value", "a\u{202E}b\u{85}c\u{200F}\"<&\u{7F}");
        assert_eq!(
            h.finish(),
            " value=\"a&#x202E;b\u{85}c&#x200F;&quot;&lt;&amp;&#x7F;\""
        );
    }

    #[test]
    fn spans_wrap_raw_ranges_and_placeholders_do_not_shift() {
        let mut h = Html::new();
        // "a<\u{202E}b": spans on the raw bytes [1, 2) and [2, 5).
        h.text_spans(
            "a<\u{202E}b",
            &[(1, 2, "<mark>"), (2, 5, "<mark>")],
            "</mark>",
        );
        assert_eq!(
            h.finish(),
            "a<mark>&lt;</mark><mark><span class=\"ph\">U+202E</span></mark>b"
        );
        // Invalid spans are dropped; the text is complete.
        let mut h = Html::new();
        h.text_spans(
            "é<x",
            &[(1, 2, "<mark>"), (2, 3, "<mark>"), (0, 99, "<mark>")],
            "</mark>",
        );
        assert_eq!(h.finish(), "é<mark>&lt;</mark>x");
    }

    #[test]
    fn four_byte_utf8_passes() {
        let mut h = Html::new();
        h.text("𝄞😀");
        assert_eq!(h.finish(), "𝄞😀");
    }
}
