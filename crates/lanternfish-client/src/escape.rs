//! Terminal escaping (design `rg-client.md` §7; R13's display classes plus
//! the zero-width and tag characters of `research/rd-hostile-text.md`).
//!
//! Every string the server sends is repository- or host-controlled, so it
//! passes through [`Escaper`] before any byte reaches stdout or stderr.
//! The client's own colours are added after escaping, around escaped text
//! only, so repository text can never produce an escape sequence.

/// How escapes are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A terminal: every escape is wrapped in reverse video (`ESC[7m` …
    /// `ESC[27m`), so a real control cannot pass for typed `\x1b` (OQ9).
    Tty,
    /// A pipe: plain escapes. Typed `\x1b` and a real ESC print the same;
    /// `--json` and `--escape=strict` are the exact forms.
    Pipe,
    /// `--escape=strict` on a pipe: as [`Mode::Pipe`], and `\` is `\\`, so
    /// the text can be decoded back exactly.
    Strict,
    /// `--escape=strict` on a terminal.
    StrictTty,
    /// `--raw` (refused on a terminal): the server's text unchanged.
    Raw,
}

/// Reverse video on, for the client's own escapes on a terminal.
pub const REV_ON: &str = "\x1b[7m";
/// Reverse video off.
pub const REV_OFF: &str = "\x1b[27m";

/// The display class of `c`: `Some(escape)` if it must not reach a
/// terminal as itself.
pub fn class(c: char) -> Option<String> {
    let u = c as u32;
    match u {
        0x09 => None,
        0x00..=0x1f | 0x7f | 0x80..=0x9f => Some(format!("\\x{u:02x}")),
        // Unicode's Default_Ignorable_Code_Point set (DerivedCoreProperties,
        // Unicode 16): invisible or format characters, variation selectors
        // and tags among them (review LOW 6: hidden text an agent reads),
        // which includes the bidi controls; then the line and paragraph
        // separators and the interlinear annotation characters.
        0x00ad
        | 0x034f
        | 0x061c
        | 0x115f
        | 0x1160
        | 0x17b4
        | 0x17b5
        | 0x180b..=0x180f
        | 0x200b..=0x200f
        | 0x202a..=0x202e
        | 0x2060..=0x206f
        | 0x3164
        | 0xfe00..=0xfe0f
        | 0xfeff
        | 0xffa0
        | 0xfff0..=0xfff8
        | 0x1bca0..=0x1bca3
        | 0x1d173..=0x1d17a
        | 0xe0000..=0xe0fff
        | 0x2028
        | 0x2029
        | 0xfff9..=0xfffb => Some(format!("\\u{{{u:04x}}}")),
        _ => None,
    }
}

/// Does `c` need a `\uXXXX` escape in JSON output (beyond what JSON itself
/// requires)? Every display class does.
pub fn json_class(c: char) -> bool {
    class(c).is_some()
}

/// Colours for the parts of a line (SGR sequences; the client's own).
#[derive(Debug, Clone, Copy)]
pub struct Colors {
    /// Around each match.
    pub matched: &'static str,
    /// After each coloured part.
    pub reset: &'static str,
}

/// rg's default match colour (bold red).
pub const MATCH_COLORS: Colors = Colors {
    matched: "\x1b[1;31m",
    reset: "\x1b[0m",
};

/// Escapes repository text for display.
#[derive(Debug, Clone, Copy)]
pub struct Escaper {
    mode: Mode,
}

impl Escaper {
    /// The escaper for stderr: reverse video when stderr is a terminal
    /// (§7), the plain form otherwise.
    pub fn for_stderr(tty: bool) -> Self {
        Escaper::new(if tty { Mode::Tty } else { Mode::Pipe })
    }

    /// An escaper for `mode`.
    pub fn new(mode: Mode) -> Self {
        Escaper { mode }
    }

    /// The mode.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    fn push_char(&self, out: &mut String, c: char) {
        if self.mode == Mode::Raw {
            out.push(c);
            return;
        }
        let strict = matches!(self.mode, Mode::Strict | Mode::StrictTty);
        let tty = matches!(self.mode, Mode::Tty | Mode::StrictTty);
        let esc = if strict && c == '\\' {
            Some("\\\\".to_string())
        } else {
            class(c)
        };
        match esc {
            Some(e) if tty => {
                out.push_str(REV_ON);
                out.push_str(&e);
                out.push_str(REV_OFF);
            }
            Some(e) => out.push_str(&e),
            None => out.push(c),
        }
    }

    /// `s` escaped (a path, a repo id, a ref, a message).
    pub fn text(&self, s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            self.push_char(&mut out, c);
        }
        out
    }

    /// One line of file content, escaped, with `spans` (byte ranges of the
    /// raw text, as the server sends them) coloured when `colors` is set.
    ///
    /// One CR immediately at the end of the line is a line terminator, as
    /// rg's `--crlf` treats it (design §9.1): it is not shown. A CR
    /// anywhere else is escaped.
    pub fn line(&self, text: &str, spans: &[(usize, usize)], colors: Option<&Colors>) -> String {
        let body = if self.mode != Mode::Raw {
            text.strip_suffix('\r').unwrap_or(text)
        } else {
            text
        };
        let mut out = String::with_capacity(body.len() + 16);
        let mut in_span = false;
        for (i, c) in body.char_indices() {
            if let Some(col) = colors {
                let inside = spans.iter().any(|&(s, e)| s <= i && i < e);
                if inside && !in_span {
                    out.push_str(col.matched);
                    in_span = true;
                } else if !inside && in_span {
                    out.push_str(col.reset);
                    in_span = false;
                }
            }
            self.push_char(&mut out, c);
        }
        if in_span {
            if let Some(col) = colors {
                out.push_str(col.reset);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The set is exactly Unicode's Default_Ignorable_Code_Point (as the
    /// regex crate's Unicode tables have it) plus C0, DEL, C1, U+2028,
    /// U+2029 and U+FFF9..U+FFFB, minus tab.
    #[test]
    fn display_classes_are_the_default_ignorables_and_controls() {
        let di = regex::Regex::new(r"^\p{Default_Ignorable_Code_Point}$").unwrap();
        let mut buf = [0u8; 4];
        for c in (0..=0x10ffffu32).filter_map(char::from_u32) {
            let u = c as u32;
            let want = di.is_match(c.encode_utf8(&mut buf))
                || (u < 0x20 && u != 0x09)
                || (0x7f..=0x9f).contains(&u)
                || matches!(u, 0x2028 | 0x2029 | 0xfff9..=0xfffb);
            assert_eq!(class(c).is_some(), want, "U+{u:04X}");
        }
    }
}
