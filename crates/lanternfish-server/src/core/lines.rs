//! The matching lines a run holds.
//!
//! A file can match on every one of a million short lines, so the lines of
//! a document share one buffer: a line costs its bytes and
//! [`LINE_BYTES`], not an allocation of its own.

use std::fmt;
use std::ops::{Deref, Index, Range};
use std::sync::Arc;

/// What a held line costs beside its bytes: its number and its end. It is
/// less than its JSON has beside its text, so a file's lines take no more
/// here than in an answer.
pub(super) const LINE_BYTES: usize = std::mem::size_of::<(u32, u32)>();

#[derive(Default, PartialEq, Eq)]
struct Packed<B> {
    buf: B,
    /// Each line's number, and where it ends in `buf`.
    ends: Vec<(u32, u32)>,
}

/// Numbered lines in order, shared by the groups of a document: clones
/// point to the same lines.
#[derive(PartialEq, Eq)]
pub struct Numbered<B>(Option<Arc<Packed<B>>>);

/// The text of matching lines (lossy UTF-8).
pub type Lines = Numbered<String>;

/// The own bytes of the lines whose text is not them ([`super::Group`]).
pub type RawLines = Numbered<Vec<u8>>;

impl<B> Clone for Numbered<B> {
    fn clone(&self) -> Self {
        Numbered(self.0.clone())
    }
}

impl<B> Default for Numbered<B> {
    fn default() -> Self {
        Numbered(None)
    }
}

impl<B> Numbered<B> {
    /// How many lines.
    pub fn len(&self) -> usize {
        self.0.as_ref().map_or(0, |p| p.ends.len())
    }

    /// No lines.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl<T, B> Numbered<B>
where
    T: ?Sized + Index<Range<usize>, Output = T> + 'static,
    B: Deref<Target = T>,
{
    /// The `i`-th line held: its number and its content.
    pub fn get(&self, i: usize) -> Option<(u64, &T)> {
        let p = self.0.as_deref()?;
        let &(n, end) = p.ends.get(i)?;
        let start = i.checked_sub(1).map_or(0, |before| p.ends[before].1);
        Some((n.into(), &p.buf.deref()[start as usize..end as usize]))
    }

    /// The first line.
    pub fn first(&self) -> Option<(u64, &T)> {
        self.get(0)
    }

    /// Every line, in order.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (u64, &T)> + '_ {
        // Each `i` is below the length.
        (0..self.len()).map(|i| self.get(i).unwrap_or_else(|| unreachable!()))
    }

    /// The bytes held.
    pub(super) fn bytes(&self) -> usize {
        self.0.as_deref().map_or(0, |p| {
            p.ends.last().map_or(0, |e| e.1 as usize) + p.ends.len() * LINE_BYTES
        })
    }

    /// The content of line `n`, if it is held.
    pub(super) fn of(&self, n: u64) -> Option<&T> {
        let p = self.0.as_deref()?;
        let n = u32::try_from(n).ok()?;
        let i = p.ends.binary_search_by_key(&n, |(m, _)| *m).ok()?;
        Some(self.get(i)?.1)
    }
}

// Lines show as the list of pairs they stand for.
impl fmt::Debug for Lines {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl fmt::Debug for RawLines {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// The beginning of `raw` that shows what an answer shows of it, when that
/// is `max` bytes of its text: no less than the text needs to be cut at the
/// same character and to be known as cut, and as altered or not. Without
/// `max` a line is wanted for its number alone.
///
/// A character, or a sequence of bytes that is none, takes at most 4 bytes,
/// and is in the text at no smaller an offset than in `raw`. So whatever
/// covers offset `max` of the text ends in `raw` by `max + 4`, and the
/// bytes kept past that keep it whole.
pub(super) fn beginning(raw: &[u8], max: usize) -> &[u8] {
    if max == 0 {
        return &[];
    }
    let mut end = max.saturating_add(16);
    if end >= raw.len() {
        return raw;
    }
    // At the start of a character, so that the cut alters nothing.
    for _ in 0..3 {
        if raw[end] & 0xc0 != 0x80 {
            break;
        }
        end -= 1;
    }
    &raw[..end]
}

/// Where the matches are in the first lines of a document: per line its
/// `[start, end)` byte offsets of the lossy text, packed like the lines.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HeldSpans {
    all: Vec<(u32, u32)>,
    /// Where each line's end in `all`.
    ends: Vec<u32>,
}

impl HeldSpans {
    pub(super) fn push(&mut self, line: &[(usize, usize)]) {
        // An answer cuts a line, and its spans, far before 4 GiB.
        let at = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        self.all.extend(line.iter().map(|&(s, e)| (at(s), at(e))));
        self.ends.push(at(self.all.len()));
    }

    /// The spans of each line.
    pub fn iter(&self) -> impl Iterator<Item = Vec<(usize, usize)>> + '_ {
        let mut start = 0;
        self.ends.iter().map(move |&end| {
            let line = &self.all[start as usize..end as usize];
            start = end;
            line.iter()
                .map(|&(s, e)| (s as usize, e as usize))
                .collect()
        })
    }

    /// The bytes held.
    pub(super) fn bytes(&self) -> usize {
        std::mem::size_of_val(&self.all[..]) + std::mem::size_of_val(&self.ends[..])
    }

    pub(super) fn shrink(&mut self) {
        self.all.shrink_to_fit();
        self.ends.shrink_to_fit();
    }
}

/// Builds the lines of one document.
#[derive(Default)]
pub(crate) struct LinesBuf {
    text: Packed<String>,
    raw: Packed<Vec<u8>>,
    /// A line number or the size of all is past `u32`.
    over: bool,
}

impl LinesBuf {
    /// Line `n` is `raw`: its text, and its own bytes too when the text is
    /// not them.
    pub(crate) fn push(&mut self, n: u64, raw: &[u8]) {
        let text = String::from_utf8_lossy(raw);
        let mut at = |n: u64, end: usize| match (u32::try_from(n), u32::try_from(end)) {
            (Ok(n), Ok(end)) => (n, end),
            _ => {
                self.over = true;
                (0, 0)
            }
        };
        if matches!(text, std::borrow::Cow::Owned(_)) {
            self.raw.buf.extend_from_slice(raw);
            self.raw.ends.push(at(n, self.raw.buf.len()));
        }
        self.text.buf.push_str(&text);
        self.text.ends.push(at(n, self.text.buf.len()));
    }

    /// The lines; `None` when a number or their size is past `u32`, which
    /// no indexed file reaches.
    pub(crate) fn finish(mut self) -> Option<(Lines, RawLines)> {
        if self.over {
            return None;
        }
        self.text.buf.shrink_to_fit();
        self.text.ends.shrink_to_fit();
        self.raw.buf.shrink_to_fit();
        self.raw.ends.shrink_to_fit();
        fn shared<B>(p: Packed<B>) -> Numbered<B> {
            Numbered((!p.ends.is_empty()).then(|| Arc::new(p)))
        }
        Some((shared(self.text), shared(self.raw)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_come_back_as_they_were_given() {
        let given: [(u64, &[u8]); 5] = [
            (2, b"plain"),
            (3, b""),
            (7, b"caf\xe9"),
            (9, "é".as_bytes()),
            (12, b"\xff"),
        ];
        let mut b = LinesBuf::default();
        for (n, raw) in given {
            b.push(n, raw);
        }
        let (text, raw) = b.finish().unwrap();
        let want: Vec<(u64, String)> = given
            .iter()
            .map(|(n, r)| (*n, String::from_utf8_lossy(r).into_owned()))
            .collect();
        assert_eq!(format!("{text:?}"), format!("{want:?}"));
        assert_eq!(text.first(), Some((2, "plain")));
        assert_eq!(text.get(5), None);
        assert_eq!(raw.len(), 2);
        assert_eq!(raw.of(7), Some(&b"caf\xe9"[..]));
        assert_eq!(raw.of(12), Some(&b"\xff"[..]));
        assert_eq!(raw.of(9), None);
        let (text, raw) = LinesBuf::default().finish().unwrap();
        assert!(text.is_empty() && raw.is_empty() && text == Lines::default());
        assert_eq!(text.first(), None);
        let mut b = LinesBuf::default();
        b.push(1 << 32, b"x");
        assert!(b.finish().is_none());
    }

    /// Of every line, whole or cut anywhere, the beginning that is held
    /// shows the same text, cut or not, altered or not, as the line.
    #[test]
    fn the_beginning_of_a_line_shows_what_the_line_shows() {
        use crate::search_code::cut;
        use lanternfish_core::is_lossy;
        let units: [&[u8]; 8] = [
            b"a",
            "é".as_bytes(),
            "€".as_bytes(),
            "𝄞".as_bytes(),
            b"\xff",
            b"\xe2\x82",
            b"\xf0\x9f\x98",
            b"\x80",
        ];
        for a in units {
            for b in units {
                for lead in 0..5 {
                    let line = [&b"x".repeat(lead)[..], &[a, b].concat().repeat(20)].concat();
                    for n in 0..=line.len() {
                        let raw = &line[..n];
                        for max in 1..40 {
                            let held = beginning(raw, max);
                            assert!(held.len() <= max + 16 && raw.starts_with(held));
                            let whole = cut(&String::from_utf8_lossy(raw), max);
                            let got = cut(&String::from_utf8_lossy(held), max);
                            assert_eq!(got, whole, "{raw:?} {max}");
                            assert_eq!(is_lossy(held, &got.0), is_lossy(raw, &whole.0));
                            if std::str::from_utf8(raw).is_ok() {
                                assert!(std::str::from_utf8(held).is_ok());
                            }
                        }
                    }
                }
            }
        }
        assert!(beginning(b"abc", 0).is_empty());
        assert_eq!(beginning(b"abc", usize::MAX), b"abc");
    }
}
