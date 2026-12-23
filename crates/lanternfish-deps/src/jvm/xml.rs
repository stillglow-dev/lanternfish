//! A small, bounded XML element reader for `pom.xml`.
//!
//! It understands elements, attributes (skipped), text, comments, CDATA,
//! processing instructions and a DOCTYPE (skipped, internal subset
//! included). Entities are never expanded beyond the five predefined ones
//! and numeric character references, so there is no entity-expansion
//! attack surface; an element with any other one says so. Nesting is capped; nothing here panics on any input.

/// One element: local name (namespace prefix dropped), 1-based line of its
/// start tag, concatenated direct text, and child elements.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Element {
    pub name: String,
    pub line: u32,
    pub text: String,
    pub children: Vec<Element>,
    /// Line of the first entity in the direct text that is not expanded. It
    /// can stand for text or for child elements.
    pub entity: Option<u32>,
}

impl Element {
    /// First child named `name`.
    pub fn child(&self, name: &str) -> Option<&Element> {
        self.children.iter().find(|c| c.name == name)
    }

    /// Every child named `name`.
    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// Trimmed text of the first child named `name`, if non-empty.
    pub fn text_of(&self, name: &str) -> Option<&str> {
        self.child(name)
            .map(|c| c.text.trim())
            .filter(|t| !t.is_empty())
    }

    /// Follow a path of child names.
    pub fn path(&self, names: &[&str]) -> Option<&Element> {
        let mut cur = self;
        for n in names {
            cur = cur.child(n)?;
        }
        Some(cur)
    }
}

/// Why a document was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct XmlError {
    pub line: u32,
    pub message: String,
    /// The nesting cap (not malformed syntax) stopped parsing.
    pub depth_cap: bool,
}

struct Cursor<'a> {
    b: &'a [u8],
    i: usize,
    line: u32,
}

impl Cursor<'_> {
    fn peek(&self) -> Option<u8> {
        self.b.get(self.i).copied()
    }

    fn starts_with(&self, s: &[u8]) -> bool {
        self.b.get(self.i..).is_some_and(|r| r.starts_with(s))
    }

    fn bump(&mut self) -> Option<u8> {
        let c = self.peek()?;
        self.i += 1;
        if c == b'\n' {
            self.line = self.line.saturating_add(1);
        }
        Some(c)
    }

    fn advance(&mut self, n: usize) {
        for _ in 0..n {
            if self.bump().is_none() {
                break;
            }
        }
    }

    /// Skip up to and including `end`; false if the input ends first.
    fn skip_past(&mut self, end: &[u8]) -> bool {
        while self.peek().is_some() {
            if self.starts_with(end) {
                self.advance(end.len());
                return true;
            }
            self.bump();
        }
        false
    }

    fn err(&self, message: impl Into<String>) -> XmlError {
        XmlError {
            line: self.line,
            message: message.into(),
            depth_cap: false,
        }
    }
}

fn is_name_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b':') || c >= 0x80
}

fn local_name(qname: &str) -> &str {
    qname.rsplit(':').next().unwrap_or(qname)
}

/// Where the first entity reference `&name;` of `s` starts. A character by
/// its number is none.
pub(crate) fn entity_at(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        crate::work::step(1);
        if b[i] != b'&' {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while b.get(i).copied().is_some_and(is_name_byte) {
            i += 1;
        }
        if i > start + 1 && b.get(i) == Some(&b';') {
            return Some(start);
        }
    }
    None
}

/// The line of the first entity of the text `raw`, which starts on `line`,
/// that [`decode_entities`] keeps.
fn unknown_entity(raw: &str, line: u32) -> Option<u32> {
    let mut at = 0;
    loop {
        let rest = raw.get(at..)?;
        let i = entity_at(rest)?;
        let known = ["&lt;", "&gt;", "&amp;", "&quot;", "&apos;"];
        if !known.iter().any(|k| rest[i..].starts_with(k)) {
            let before = raw[..at + i].bytes().filter(|&c| c == b'\n').count();
            return Some(line.saturating_add(u32::try_from(before).unwrap_or(u32::MAX)));
        }
        at += i + 1;
    }
}

/// Decode the predefined entities and numeric references in `raw`.
/// Unknown entities are kept verbatim.
fn decode_entities(raw: &str, out: &mut String) {
    let mut rest = raw;
    while let Some(amp) = rest.find('&') {
        out.push_str(rest.get(..amp).unwrap_or(""));
        let after = rest.get(amp..).unwrap_or("");
        let Some(semi) = after.find(';').filter(|&s| s <= 12) else {
            out.push('&');
            rest = after.get(1..).unwrap_or("");
            continue;
        };
        let ent = after.get(1..semi).unwrap_or("");
        let decoded = match ent {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => {
                let num = if let Some(h) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X"))
                {
                    u32::from_str_radix(h, 16).ok()
                } else if let Some(d) = ent.strip_prefix('#') {
                    d.parse::<u32>().ok()
                } else {
                    None
                };
                num.and_then(char::from_u32)
            }
        };
        match decoded {
            Some(c) => out.push(c),
            None => out.push_str(after.get(..=semi).unwrap_or("")),
        }
        rest = after.get(semi + 1..).unwrap_or("");
    }
    out.push_str(rest);
}

/// Parse `src` into its root element. `max_nesting` bounds element depth;
/// `max_elements` bounds the total element count.
pub(crate) fn parse(
    src: &str,
    max_nesting: usize,
    max_elements: usize,
) -> Result<Element, XmlError> {
    let mut c = Cursor {
        b: src.as_bytes(),
        i: 0,
        line: 1,
    };
    // Open elements; the bottom is a synthetic document node.
    let mut stack: Vec<Element> = vec![Element::default()];
    let mut count = 0usize;
    while let Some(ch) = c.peek() {
        if ch != b'<' {
            // Text run.
            let (start, line) = (c.i, c.line);
            while c.peek().is_some_and(|x| x != b'<') {
                c.bump();
            }
            let raw = src.get(start..c.i).unwrap_or("");
            if stack.len() > 1 {
                if let Some(top) = stack.last_mut() {
                    decode_entities(raw, &mut top.text);
                    top.entity = top.entity.or_else(|| unknown_entity(raw, line));
                }
            } else if !raw.trim().is_empty() {
                return Err(c.err("text outside the root element"));
            }
            continue;
        }
        if c.starts_with(b"<!--") {
            if !c.skip_past(b"-->") {
                return Err(c.err("unterminated comment"));
            }
        } else if c.starts_with(b"<![CDATA[") {
            c.advance(9);
            let start = c.i;
            if !c.skip_past(b"]]>") {
                return Err(c.err("unterminated CDATA"));
            }
            let body = src.get(start..c.i.saturating_sub(3)).unwrap_or("");
            if let Some(top) = stack.last_mut() {
                top.text.push_str(body);
            }
        } else if c.starts_with(b"<?") {
            if !c.skip_past(b"?>") {
                return Err(c.err("unterminated processing instruction"));
            }
        } else if c.starts_with(b"<!") {
            // DOCTYPE or other declaration: skip, honoring an internal subset.
            let mut bracket = 0usize;
            let mut closed = false;
            c.advance(2);
            while let Some(x) = c.peek() {
                // A comment or an instruction can hold any character.
                let end: &[u8] = match x {
                    b'<' if c.starts_with(b"<!--") => b"-->",
                    b'<' if c.starts_with(b"<?") => b"?>",
                    b'"' => b"\"",
                    b'\'' => b"'",
                    _ => b"",
                };
                c.bump();
                match x {
                    _ if !end.is_empty() => {
                        if !c.skip_past(end) {
                            break;
                        }
                    }
                    b'[' => bracket += 1,
                    b']' => bracket = bracket.saturating_sub(1),
                    b'>' if bracket == 0 => {
                        closed = true;
                        break;
                    }
                    _ => {}
                }
            }
            if !closed {
                return Err(c.err("unterminated declaration"));
            }
        } else if c.starts_with(b"</") {
            c.advance(2);
            let start = c.i;
            while c.peek().is_some_and(is_name_byte) {
                c.bump();
            }
            let qname = src.get(start..c.i).unwrap_or("");
            while c.peek().is_some_and(|x| x.is_ascii_whitespace()) {
                c.bump();
            }
            if c.bump() != Some(b'>') {
                return Err(c.err("malformed end tag"));
            }
            if stack.len() <= 1 {
                return Err(c.err(format!("unexpected </{qname}>")));
            }
            let Some(done) = stack.pop() else {
                return Err(c.err("unbalanced end tag"));
            };
            if done.name != local_name(qname) {
                return Err(c.err(format!(
                    "</{qname}> closes <{}> opened on line {}",
                    done.name, done.line
                )));
            }
            if let Some(parent) = stack.last_mut() {
                parent.children.push(done);
            }
            if stack.len() == 1 {
                // Root closed: ignore trailing misc (comments, whitespace).
                break;
            }
        } else {
            // Start tag.
            let line = c.line;
            c.bump();
            let start = c.i;
            while c.peek().is_some_and(is_name_byte) {
                c.bump();
            }
            let qname = src.get(start..c.i).unwrap_or("");
            if qname.is_empty() {
                return Err(c.err("malformed start tag"));
            }
            // Attributes: skip, honoring quotes.
            let mut self_closing = false;
            loop {
                match c.bump() {
                    None => return Err(c.err("unterminated start tag")),
                    Some(b'"') => {
                        if !c.skip_past(b"\"") {
                            return Err(c.err("unterminated attribute"));
                        }
                    }
                    Some(b'\'') => {
                        if !c.skip_past(b"'") {
                            return Err(c.err("unterminated attribute"));
                        }
                    }
                    Some(b'/') if c.peek() == Some(b'>') => {
                        c.bump();
                        self_closing = true;
                        break;
                    }
                    Some(b'>') => break,
                    Some(_) => {}
                }
            }
            if stack.len() == 1 && stack.first().is_some_and(|d| !d.children.is_empty()) {
                return Err(c.err("more than one root element"));
            }
            count += 1;
            if count > max_elements {
                return Err(XmlError {
                    line,
                    message: format!("more than {max_elements} elements"),
                    depth_cap: true,
                });
            }
            let el = Element {
                name: local_name(qname).to_string(),
                line,
                ..Element::default()
            };
            if self_closing {
                if let Some(top) = stack.last_mut() {
                    top.children.push(el);
                }
                if stack.len() == 1 {
                    break;
                }
            } else {
                if stack.len() > max_nesting {
                    return Err(XmlError {
                        line,
                        message: format!("element nesting deeper than {max_nesting}"),
                        depth_cap: true,
                    });
                }
                stack.push(el);
            }
        }
    }
    if stack.len() != 1 {
        return Err(c.err("unclosed elements at end of input"));
    }
    stack
        .pop()
        .and_then(|doc| doc.children.into_iter().next())
        .ok_or_else(|| c.err("no root element"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nested_elements_with_lines_and_entities() {
        let src = "<?xml version=\"1.0\"?>\n<!DOCTYPE x [ <!ENTITY a \"b\"> ]>\n<project xmlns=\"u\">\n  <!-- c -->\n  <a:groupId>g&amp;h&#65;&#x42;&bogus;</a:groupId>\n  <x attr='>'/>\n  <d><![CDATA[<raw>]]></d>\n</project>\n";
        let root = parse(src, 8, 100).unwrap();
        assert_eq!(root.name, "project");
        assert_eq!(root.line, 3);
        assert_eq!(root.text_of("groupId"), Some("g&hAB&bogus;"));
        assert_eq!(root.child("groupId").unwrap().line, 5);
        assert!(root.child("x").is_some());
        assert_eq!(root.text_of("d"), Some("<raw>"));
    }

    #[test]
    fn rejects_malformed_and_deep_input() {
        assert!(parse("<a><b></a>", 8, 100).is_err());
        assert!(parse("<a>", 8, 100).is_err());
        assert!(parse("", 8, 100).is_err());
        assert!(parse("<a/><b/>", 8, 100).is_ok()); // trailing content after root ignored
        let deep = "<a>".repeat(10) + &"</a>".repeat(10);
        let e = parse(&deep, 5, 100).unwrap_err();
        assert!(e.depth_cap);
        let many = format!("<r>{}</r>", "<x/>".repeat(50));
        assert!(parse(&many, 5, 10).unwrap_err().depth_cap);
    }

    #[test]
    fn never_panics_on_truncations() {
        let src = "<p><a x=\"1\">t&amp;<![CDATA[z]]></a><!-- q --><?pi?></p>";
        for i in 0..=src.len() {
            if let Some(s) = src.get(..i) {
                let _ = parse(s, 8, 100);
            }
        }
    }

    /// A bracket between quotes, and a quote in a comment, are text.
    #[test]
    fn a_declaration_ends_where_it_ends() {
        for subset in [
            "<!ENTITY a \"[\">",
            "<!ENTITY a ']>'>",
            "<!-- it's ]> -->",
            "<?a ' ]> ?>",
        ] {
            let src = format!("<!DOCTYPE p [{subset}]>\n<p>x<!-- ]> --></p>");
            let root = parse(&src, 8, 100).unwrap_or_else(|e| panic!("{subset}: {e:?}"));
            assert_eq!(
                (root.name.as_str(), root.text.as_str()),
                ("p", "x"),
                "{subset}"
            );
        }
        assert!(parse("<!DOCTYPE p [<!ENTITY a \"]>\n<p/>", 8, 100).is_err());
    }
}
