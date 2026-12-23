//! JSON with what a lockfile reader needs and `serde_json::Value` does not
//! keep: members in file order, the line of each key at any depth, and
//! whether a key was given twice.

use std::borrow::Cow;
use std::collections::HashSet;

use serde::de::IgnoredAny;

/// A value. Arrays are checked but not kept: no list in an npm lockfile
/// says anything about entries or edges.
#[derive(Debug)]
pub(super) enum Value<'t> {
    Text(Cow<'t, str>),
    Bool(bool),
    /// As written.
    Number(&'t str),
    Object(Object<'t>),
    /// An array of nothing but text, or an empty one.
    Texts(Vec<Cow<'t, str>>),
    /// `null` or another array.
    Other,
}

/// An object's members in file order. Of a key given twice only the last
/// is here, as in npm, and [`Document::repeated`] counts the others.
#[derive(Debug)]
pub(super) struct Object<'t> {
    pub(super) members: Vec<Member<'t>>,
}

#[derive(Debug)]
pub(super) struct Member<'t> {
    pub(super) key: Cow<'t, str>,
    /// Line of the key (1-based).
    pub(super) line: u32,
    pub(super) value: Value<'t>,
}

impl<'t> Object<'t> {
    /// Looks through all members: for a fixed number of keys per object,
    /// never for keys that come from the file.
    pub(super) fn get(&self, key: &str) -> Option<&Value<'t>> {
        self.members.iter().find(|m| m.key == key).map(|m| &m.value)
    }
}

/// A whole file.
#[derive(Debug)]
pub(super) struct Document<'t> {
    pub(super) value: Value<'t>,
    /// Members dropped because their key came again, in the whole file.
    pub(super) repeated: u64,
}

/// Why there is no document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stop {
    /// Nested deeper than the cap.
    Depth,
    /// Not JSON.
    Syntax,
}

/// Parse a file. Recursion stops at `max_nesting` objects and arrays.
pub(super) fn parse(text: &str, max_nesting: usize) -> Result<Document<'_>, Stop> {
    let mut p = Parser {
        text,
        at: 0,
        line: 1,
        max_nesting,
        repeated: 0,
    };
    let value = p.value(0)?;
    p.space();
    if p.at != text.len() {
        return Err(Stop::Syntax);
    }
    // The parser above only finds its way. What is valid (numbers, escapes,
    // control characters) is decided here; the nesting is known to be small.
    serde_json::from_str::<IgnoredAny>(text).map_err(|_| Stop::Syntax)?;
    Ok(Document {
        value,
        repeated: p.repeated,
    })
}

struct Parser<'t> {
    text: &'t str,
    at: usize,
    line: u32,
    max_nesting: usize,
    repeated: u64,
}

impl<'t> Parser<'t> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn space(&mut self) {
        while let Some(c) = self.peek() {
            match c {
                b'\n' => self.line = self.line.saturating_add(1),
                b' ' | b'\t' | b'\r' => {}
                _ => break,
            }
            self.at += 1;
        }
    }

    /// Skip space, then take `c` if it is next.
    fn take(&mut self, c: u8) -> bool {
        self.space();
        let found = self.peek() == Some(c);
        self.at += usize::from(found);
        found
    }

    /// `outside`: how many objects and arrays enclose the value.
    fn value(&mut self, outside: usize) -> Result<Value<'t>, Stop> {
        self.space();
        match self.peek() {
            Some(b'{' | b'[') if outside >= self.max_nesting => Err(Stop::Depth),
            Some(b'{') => self.object(outside + 1).map(Value::Object),
            Some(b'[') => self.array(outside + 1),
            Some(b'"') => self.string().map(Value::Text),
            _ => self.word(),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Object<'t>, Stop> {
        self.at += 1;
        let mut members = Vec::new();
        if !self.take(b'}') {
            loop {
                self.space();
                let line = self.line;
                if self.peek() != Some(b'"') {
                    return Err(Stop::Syntax);
                }
                let key = self.string()?;
                if !self.take(b':') {
                    return Err(Stop::Syntax);
                }
                let value = self.value(depth)?;
                members.push(Member { key, line, value });
                if self.take(b'}') {
                    break;
                }
                if !self.take(b',') {
                    return Err(Stop::Syntax);
                }
            }
        }
        self.drop_repeated(&mut members);
        Ok(Object { members })
    }

    fn drop_repeated(&mut self, members: &mut Vec<Member<'t>>) {
        if members.len() < 2 {
            return;
        }
        let mut seen: HashSet<&str> = HashSet::with_capacity(members.len());
        let mut last: Vec<bool> = members.iter().rev().map(|m| seen.insert(&m.key)).collect();
        let dropped = last.iter().filter(|l| !**l).count();
        if dropped > 0 {
            self.repeated = self.repeated.saturating_add(dropped as u64);
            // `last` runs from the end, so popping gives file order.
            members.retain(|_| last.pop().unwrap_or(true));
        }
    }

    fn array(&mut self, depth: usize) -> Result<Value<'t>, Stop> {
        self.at += 1;
        let mut texts = Some(Vec::new());
        if !self.take(b']') {
            loop {
                match self.value(depth)? {
                    Value::Text(text) => {
                        if let Some(texts) = &mut texts {
                            texts.push(text);
                        }
                    }
                    _ => texts = None,
                }
                if self.take(b']') {
                    break;
                }
                if !self.take(b',') {
                    return Err(Stop::Syntax);
                }
            }
        }
        Ok(texts.map_or(Value::Other, Value::Texts))
    }

    fn string(&mut self) -> Result<Cow<'t, str>, Stop> {
        let open = self.at;
        let mut escaped = false;
        loop {
            self.at += 1;
            match self.peek() {
                None => return Err(Stop::Syntax),
                Some(b'"') => break,
                Some(b'\\') => {
                    escaped = true;
                    self.at += 1;
                }
                Some(_) => {}
            }
        }
        let close = self.at;
        self.at += 1;
        if escaped {
            let quoted = self.text.get(open..=close).ok_or(Stop::Syntax)?;
            serde_json::from_str(quoted)
                .map(Cow::Owned)
                .map_err(|_| Stop::Syntax)
        } else {
            let inner = self.text.get(open + 1..close).ok_or(Stop::Syntax)?;
            Ok(Cow::Borrowed(inner))
        }
    }

    fn word(&mut self) -> Result<Value<'t>, Stop> {
        let start = self.at;
        while !matches!(
            self.peek(),
            None | Some(b',' | b':' | b']' | b'}' | b' ' | b'\t' | b'\r' | b'\n')
        ) {
            self.at += 1;
        }
        match self.text.get(start..self.at) {
            None | Some("") => Err(Stop::Syntax),
            Some("true") => Ok(Value::Bool(true)),
            Some("false") => Ok(Value::Bool(false)),
            Some("null") => Ok(Value::Other),
            Some(number) => Ok(Value::Number(number)),
        }
    }
}
