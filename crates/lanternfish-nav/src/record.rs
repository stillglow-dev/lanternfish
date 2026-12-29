//! The nav record of one `(blob, grammar)`: what one parse produced
//! (docs/design/nav.md §4.1), and its byte encoding (§4.5).
//!
//! A record is a pure function of `(grammar, content, nav scheme)`, except
//! for the two statuses only the supervisor writes: `timeout` (the
//! wall-clock backstop, residual N-R1) and `crash`. It holds no path, ref,
//! repo or occurrence count.
//!
//! Encoding, all integers LEB128 varints unless noted:
//!
//! ```text
//! status        u8
//! flags         u8         bit 0: has_errors; other bits zero
//! [backstop_ms]            only for status `timeout`
//! n_defs, then n x { start delta from the previous def's start, len, kind u8 }
//! n_noncode, then n x { start delta from the previous span's end, len, class u8 }
//! n_errors, then n x { start delta from the previous span's end, len }
//! imports       u8         the import table's status
//! n_imports, then n x { module start delta from the previous import's
//!                       module start, module len, form u8,
//!                       [member start, member len],
//!                       [local start, local len] }
//! crc           u32 LE     CRC-32 of every byte before it
//! ```
//!
//! An import's form: bits 0-1 say what it binds (0 a name, 1 the module's
//! own name, 2 every name, 3 none), bit 2 that a member follows; the local
//! range follows only for a name. Member and local starts are absolute.
//!
//! [`NavRecord::decode`] rejects anything [`NavRecord::encode`] would not
//! write: a bad CRC, an unknown status, kind or class, a set flag bit,
//! out-of-order, overlapping, empty or out-of-bounds ranges against the
//! content length, lists on a failure status, defs inside error regions,
//! and trailing bytes.

use std::fmt;

use crate::crc::crc32;
use crate::imports::{Import, ImportStatus, ImportTable, Local, MAX_IMPORTS, Span};

/// What a definition defines. The `u8` codes are part of the record
/// encoding and never change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum DefKind {
    Function = 0,
    Method = 1,
    Class = 2,
    Interface = 3,
    Type = 4,
    Module = 5,
    Macro = 6,
    Constant = 7,
    Variable = 8,
    Field = 9,
    Enum = 10,
}

impl DefKind {
    /// Every kind, in code order.
    pub const ALL: [DefKind; 11] = [
        DefKind::Function,
        DefKind::Method,
        DefKind::Class,
        DefKind::Interface,
        DefKind::Type,
        DefKind::Module,
        DefKind::Macro,
        DefKind::Constant,
        DefKind::Variable,
        DefKind::Field,
        DefKind::Enum,
    ];

    /// The name used in responses and in `@definition.<name>` captures.
    pub const fn name(self) -> &'static str {
        match self {
            DefKind::Function => "function",
            DefKind::Method => "method",
            DefKind::Class => "class",
            DefKind::Interface => "interface",
            DefKind::Type => "type",
            DefKind::Module => "module",
            DefKind::Macro => "macro",
            DefKind::Constant => "constant",
            DefKind::Variable => "variable",
            DefKind::Field => "field",
            DefKind::Enum => "enum",
        }
    }

    /// The kind named by a capture's suffix (`definition.<suffix>`).
    pub fn from_name(name: &str) -> Option<DefKind> {
        DefKind::ALL.into_iter().find(|k| k.name() == name)
    }

    fn from_code(code: u8) -> Option<DefKind> {
        DefKind::ALL.into_iter().find(|k| *k as u8 == code)
    }
}

/// One definition: the byte range of its `@name` capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Def {
    pub start: u32,
    pub len: u32,
    pub kind: DefKind,
}

/// The class of a non-code span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum SpanClass {
    Comment = 0,
    String = 1,
}

impl SpanClass {
    /// The role name (`comment`, `string`).
    pub const fn name(self) -> &'static str {
        match self {
            SpanClass::Comment => "comment",
            SpanClass::String => "string",
        }
    }
}

/// A comment or string span (merged, sorted, disjoint).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NonCode {
    pub start: u32,
    pub len: u32,
    pub class: SpanClass,
}

/// A parse-error region, widened to whole lines (merged, sorted, disjoint).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ErrorSpan {
    pub start: u32,
    pub len: u32,
}

/// The outcome of one `(blob, grammar)`. Every status but `Ok` makes all
/// of that blob's rows `unparsed` with [`Status::reason`] as the reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Status {
    /// Parsed; defs, comment and string spans and error regions apply.
    Ok,
    /// Over `NavLimits::max_file_bytes`.
    TooLarge,
    /// A line over `NavLimits::max_line_bytes`.
    LongLines,
    /// Bracket, indent or preprocessor nesting over `NavLimits::max_nesting`.
    TooDeep,
    /// The deterministic parse-work budget ran out.
    ParseBudget,
    /// The tree-size or query-work budget ran out (or the query match limit
    /// was exceeded): partial results are discarded, never kept.
    NodeBudget,
    /// The supervisor's wall-clock backstop killed the worker twice
    /// (nondeterministic, residual N-R1). Records the backstop it ran under.
    Timeout { backstop_ms: u32 },
    /// The worker died on this blob twice, the second time alone in a
    /// fresh worker.
    Crash,
    /// The grammar could not be loaded by this binary (ABI outside 13-15).
    /// Served as `unsupported_language`.
    GrammarUnavailable,
}

impl Status {
    const fn code(self) -> u8 {
        match self {
            Status::Ok => 0,
            Status::TooLarge => 1,
            Status::LongLines => 2,
            Status::TooDeep => 3,
            Status::ParseBudget => 4,
            Status::NodeBudget => 5,
            Status::Timeout { .. } => 6,
            Status::Crash => 7,
            Status::GrammarUnavailable => 8,
        }
    }

    /// The `unparsed` reason this status is served as (design §3.1), or
    /// `None` for `Ok`.
    pub const fn reason(self) -> Option<&'static str> {
        match self {
            Status::Ok => None,
            Status::TooLarge => Some("too_large"),
            Status::LongLines => Some("long_lines"),
            Status::TooDeep => Some("too_deep"),
            Status::ParseBudget => Some("parse_budget"),
            Status::NodeBudget => Some("node_budget"),
            Status::Timeout { .. } => Some("timeout"),
            Status::Crash => Some("crash"),
            Status::GrammarUnavailable => Some("unsupported_language"),
        }
    }

    /// Statuses only the supervisor may write. A worker frame carrying one
    /// is malformed.
    pub const fn is_supervisor_only(self) -> bool {
        matches!(self, Status::Timeout { .. } | Status::Crash)
    }
}

/// One record.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NavRecord {
    pub status: Status,
    /// The tree had ERROR or MISSING nodes (`Ok` only).
    pub has_errors: bool,
    pub defs: Vec<Def>,
    pub noncode: Vec<NonCode>,
    pub errors: Vec<ErrorSpan>,
    /// The file's imports ([`crate::imports`]). `Unreadable` and empty on
    /// a failure status and on a record with errors.
    pub imports: ImportTable,
}

/// Why bytes did not decode as a record. Never shown to a caller (design
/// §8.4): the reader treats the doc as `nav_unavailable` and counts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordError(pub &'static str);

impl fmt::Display for RecordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid nav record: {}", self.0)
    }
}

impl std::error::Error for RecordError {}

impl NavRecord {
    /// A record with a failure status and no data.
    pub fn failed(status: Status) -> NavRecord {
        NavRecord {
            status,
            has_errors: false,
            defs: Vec::new(),
            noncode: Vec::new(),
            errors: Vec::new(),
            imports: ImportTable::unknown(ImportStatus::Unreadable),
        }
    }

    /// The bytes of this record. Panics only on a record that
    /// [`NavRecord::validate`] rejects, which `extract` never builds.
    pub fn encode(&self) -> Vec<u8> {
        let mut b =
            Vec::with_capacity(8 + 4 * (self.defs.len() + self.noncode.len() + self.errors.len()));
        b.push(self.status.code());
        b.push(u8::from(self.has_errors));
        if let Status::Timeout { backstop_ms } = self.status {
            put(&mut b, u64::from(backstop_ms));
        }
        put(&mut b, self.defs.len() as u64);
        let mut prev = 0u32;
        for d in &self.defs {
            put(&mut b, u64::from(d.start - prev));
            put(&mut b, u64::from(d.len));
            b.push(d.kind as u8);
            prev = d.start;
        }
        put(&mut b, self.noncode.len() as u64);
        let mut end = 0u32;
        for s in &self.noncode {
            put(&mut b, u64::from(s.start - end));
            put(&mut b, u64::from(s.len));
            b.push(s.class as u8);
            end = s.start + s.len;
        }
        put(&mut b, self.errors.len() as u64);
        let mut end = 0u32;
        for s in &self.errors {
            put(&mut b, u64::from(s.start - end));
            put(&mut b, u64::from(s.len));
            end = s.start + s.len;
        }
        b.push(import_status_code(self.imports.status));
        put(&mut b, self.imports.items.len() as u64);
        let mut prev = 0u32;
        for i in &self.imports.items {
            put(&mut b, u64::from(i.module.start - prev));
            put(&mut b, u64::from(i.module.len));
            let (form, local) = match i.local {
                Local::Named(s) => (0u8, Some(s)),
                Local::Implicit => (1, None),
                Local::Wildcard => (2, None),
                Local::Unbound => (3, None),
            };
            b.push(form | (u8::from(i.member.is_some()) << 2));
            for s in [i.member, local].into_iter().flatten() {
                put(&mut b, u64::from(s.start));
                put(&mut b, u64::from(s.len));
            }
            prev = i.module.start;
        }
        let crc = crc32(&b);
        b.extend_from_slice(&crc.to_le_bytes());
        b
    }

    /// Decode and validate `bytes` as the record of a blob of
    /// `content_len` bytes.
    pub fn decode(bytes: &[u8], content_len: u64) -> Result<NavRecord, RecordError> {
        if bytes.len() < 4 {
            return Err(RecordError("short"));
        }
        let (body, crc) = bytes.split_at(bytes.len() - 4);
        let stored = u32::from_le_bytes([crc[0], crc[1], crc[2], crc[3]]);
        if crc32(body) != stored {
            return Err(RecordError("crc mismatch"));
        }
        let mut r = Reader { b: body, at: 0 };
        let code = r.byte()?;
        let flags = r.byte()?;
        if flags & !1 != 0 {
            return Err(RecordError("unknown flag bits"));
        }
        let status = match code {
            0 => Status::Ok,
            1 => Status::TooLarge,
            2 => Status::LongLines,
            3 => Status::TooDeep,
            4 => Status::ParseBudget,
            5 => Status::NodeBudget,
            6 => Status::Timeout {
                backstop_ms: u32::try_from(r.var()?)
                    .map_err(|_| RecordError("backstop out of range"))?,
            },
            7 => Status::Crash,
            8 => Status::GrammarUnavailable,
            _ => return Err(RecordError("unknown status")),
        };
        let n = r.count()?;
        let mut defs = Vec::with_capacity(n);
        let mut prev = 0u64;
        for _ in 0..n {
            let start = prev
                .checked_add(r.var()?)
                .ok_or(RecordError("offset overflow"))?;
            let len = r.var()?;
            let kind = DefKind::from_code(r.byte()?).ok_or(RecordError("unknown kind"))?;
            defs.push(Def {
                start: u32_of(start)?,
                len: u32_of(len)?,
                kind,
            });
            prev = start;
        }
        let n = r.count()?;
        let mut noncode = Vec::with_capacity(n);
        let mut end = 0u64;
        for _ in 0..n {
            let start = end
                .checked_add(r.var()?)
                .ok_or(RecordError("offset overflow"))?;
            let len = r.var()?;
            let class = match r.byte()? {
                0 => SpanClass::Comment,
                1 => SpanClass::String,
                _ => return Err(RecordError("unknown span class")),
            };
            noncode.push(NonCode {
                start: u32_of(start)?,
                len: u32_of(len)?,
                class,
            });
            end = start + len;
        }
        let n = r.count()?;
        let mut errors = Vec::with_capacity(n);
        let mut end = 0u64;
        for _ in 0..n {
            let start = end
                .checked_add(r.var()?)
                .ok_or(RecordError("offset overflow"))?;
            let len = r.var()?;
            errors.push(ErrorSpan {
                start: u32_of(start)?,
                len: u32_of(len)?,
            });
            end = start + len;
        }
        let import_status = match r.byte()? {
            0 => ImportStatus::Complete,
            1 => ImportStatus::Unsupported,
            2 => ImportStatus::Unreadable,
            3 => ImportStatus::TooMany,
            4 => ImportStatus::Dynamic,
            _ => return Err(RecordError("unknown import status")),
        };
        let n = r.count()?;
        if n > MAX_IMPORTS {
            return Err(RecordError("too many imports"));
        }
        let mut items = Vec::with_capacity(n);
        let mut prev = 0u64;
        for _ in 0..n {
            let start = prev
                .checked_add(r.var()?)
                .ok_or(RecordError("offset overflow"))?;
            let module = r.span_at(start)?;
            let form = r.byte()?;
            if form & !0b111 != 0 {
                return Err(RecordError("unknown import form"));
            }
            let member = if form & 0b100 != 0 {
                Some(r.span()?)
            } else {
                None
            };
            let local = match form & 0b11 {
                0 => Local::Named(r.span()?),
                1 => Local::Implicit,
                2 => Local::Wildcard,
                _ => Local::Unbound,
            };
            items.push(Import {
                module,
                member,
                local,
            });
            prev = start;
        }
        if r.at != body.len() {
            return Err(RecordError("trailing bytes"));
        }
        let rec = NavRecord {
            status,
            has_errors: flags & 1 != 0,
            defs,
            noncode,
            errors,
            imports: ImportTable {
                status: import_status,
                items,
            },
        };
        rec.validate(content_len)?;
        Ok(rec)
    }

    /// The structural rules every record obeys, against the content length.
    pub fn validate(&self, content_len: u64) -> Result<(), RecordError> {
        if self.status != Status::Ok
            && (self.has_errors
                || !self.defs.is_empty()
                || !self.noncode.is_empty()
                || !self.errors.is_empty()
                || self.imports != ImportTable::unknown(ImportStatus::Unreadable))
        {
            return Err(RecordError("data on a failure status"));
        }
        let in_bounds =
            |start: u32, len: u32| len > 0 && u64::from(start) + u64::from(len) <= content_len;
        let mut prev_end = 0u64;
        for (i, d) in self.defs.iter().enumerate() {
            if !in_bounds(d.start, d.len) {
                return Err(RecordError("def out of bounds"));
            }
            if i > 0 && u64::from(d.start) < prev_end {
                return Err(RecordError("defs out of order or overlapping"));
            }
            prev_end = u64::from(d.start) + u64::from(d.len);
        }
        for spans in [
            self.noncode
                .iter()
                .map(|s| (s.start, s.len))
                .collect::<Vec<_>>(),
            self.errors
                .iter()
                .map(|s| (s.start, s.len))
                .collect::<Vec<_>>(),
        ] {
            let mut prev_end = 0u64;
            for (i, &(start, len)) in spans.iter().enumerate() {
                if !in_bounds(start, len) {
                    return Err(RecordError("span out of bounds"));
                }
                if i > 0 && u64::from(start) < prev_end {
                    return Err(RecordError("spans out of order or overlapping"));
                }
                prev_end = u64::from(start) + u64::from(len);
            }
        }
        if !self.errors.is_empty() && !self.has_errors {
            return Err(RecordError("error spans without has_errors"));
        }
        for d in &self.defs {
            if overlaps_any(&self.errors, d.start, d.len) {
                return Err(RecordError("def inside an error region"));
            }
        }
        // Imports: a table that lists anything is one that was read whole,
        // of a tree without errors.
        let listed = matches!(
            self.imports.status,
            ImportStatus::Complete | ImportStatus::Dynamic
        );
        if listed && self.has_errors {
            return Err(RecordError("an import table on a tree with errors"));
        }
        if !listed && !self.imports.items.is_empty() {
            return Err(RecordError("imports on a table that lists none"));
        }
        if self.imports.items.len() > MAX_IMPORTS {
            return Err(RecordError("too many imports"));
        }
        let mut prev = 0u32;
        for i in &self.imports.items {
            let local = match i.local {
                Local::Named(s) => Some(s),
                Local::Implicit | Local::Wildcard | Local::Unbound => None,
            };
            for s in [Some(i.module), i.member, local].into_iter().flatten() {
                if !in_bounds(s.start, s.len) {
                    return Err(RecordError("import out of bounds"));
                }
            }
            if i.module.start < prev {
                return Err(RecordError("imports out of order"));
            }
            prev = i.module.start;
        }
        Ok(())
    }
}

/// Does `[start, start + len)` intersect any span of the sorted, disjoint
/// `errors`?
pub(crate) fn overlaps_any(errors: &[ErrorSpan], start: u32, len: u32) -> bool {
    let end = u64::from(start) + u64::from(len);
    // First span whose end is past `start`.
    let i = errors.partition_point(|e| u64::from(e.start) + u64::from(e.len) <= u64::from(start));
    errors.get(i).is_some_and(|e| u64::from(e.start) < end)
}

const fn import_status_code(s: ImportStatus) -> u8 {
    match s {
        ImportStatus::Complete => 0,
        ImportStatus::Unsupported => 1,
        ImportStatus::Unreadable => 2,
        ImportStatus::TooMany => 3,
        ImportStatus::Dynamic => 4,
    }
}

fn u32_of(v: u64) -> Result<u32, RecordError> {
    u32::try_from(v).map_err(|_| RecordError("offset out of range"))
}

fn put(b: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            b.push(byte);
            return;
        }
        b.push(byte | 0x80);
    }
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl Reader<'_> {
    fn byte(&mut self) -> Result<u8, RecordError> {
        let v = *self.b.get(self.at).ok_or(RecordError("truncated"))?;
        self.at += 1;
        Ok(v)
    }

    fn var(&mut self) -> Result<u64, RecordError> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.byte()?;
            let bits = u64::from(byte & 0x7f);
            if shift == 63 && bits > 1 {
                return Err(RecordError("varint overflow"));
            }
            v |= bits << shift;
            if byte & 0x80 == 0 {
                // Canonical form only: no trailing zero groups.
                if byte == 0 && shift > 0 {
                    return Err(RecordError("non-canonical varint"));
                }
                return Ok(v);
            }
        }
        Err(RecordError("varint too long"))
    }

    /// A range: its start and length.
    fn span(&mut self) -> Result<Span, RecordError> {
        let start = self.var()?;
        self.span_at(start)
    }

    /// A range that starts at `start`: its length.
    fn span_at(&mut self, start: u64) -> Result<Span, RecordError> {
        Ok(Span {
            start: u32_of(start)?,
            len: u32_of(self.var()?)?,
        })
    }

    /// A list length, bounded by the bytes left (each entry takes at least
    /// two bytes), so a hostile length cannot reserve unbounded memory.
    fn count(&mut self) -> Result<usize, RecordError> {
        let n = self.var()?;
        let left = (self.b.len() - self.at) as u64;
        if n > left / 2 {
            return Err(RecordError("list length exceeds the record"));
        }
        Ok(n as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> NavRecord {
        NavRecord {
            status: Status::Ok,
            has_errors: true,
            defs: vec![
                Def {
                    start: 3,
                    len: 3,
                    kind: DefKind::Function,
                },
                Def {
                    start: 200,
                    len: 70_000,
                    kind: DefKind::Enum,
                },
            ],
            noncode: vec![
                NonCode {
                    start: 0,
                    len: 2,
                    class: SpanClass::Comment,
                },
                NonCode {
                    start: 2,
                    len: 1,
                    class: SpanClass::String,
                },
            ],
            errors: vec![ErrorSpan {
                start: 100,
                len: 50,
            }],
            imports: ImportTable::unknown(ImportStatus::Unreadable),
        }
    }

    /// A record of a tree without errors, with every form of import.
    fn with_imports(status: ImportStatus) -> NavRecord {
        let s = |start, len| Span { start, len };
        NavRecord {
            status: Status::Ok,
            has_errors: false,
            defs: Vec::new(),
            noncode: Vec::new(),
            errors: Vec::new(),
            imports: ImportTable {
                status,
                items: vec![
                    Import {
                        module: s(10, 5),
                        member: None,
                        local: Local::Implicit,
                    },
                    Import {
                        module: s(30, 70_000),
                        member: Some(s(20, 3)),
                        local: Local::Named(s(24, 2)),
                    },
                    // The same statement's second name.
                    Import {
                        module: s(30, 70_000),
                        member: None,
                        local: Local::Wildcard,
                    },
                    Import {
                        module: s(70_100, 1),
                        member: None,
                        local: Local::Unbound,
                    },
                ],
            },
        }
    }

    #[test]
    fn imports_round_trip() {
        for status in [ImportStatus::Complete, ImportStatus::Dynamic] {
            let r = with_imports(status);
            assert_eq!(NavRecord::decode(&r.encode(), 70_200).unwrap(), r);
        }
        for status in [
            ImportStatus::Complete,
            ImportStatus::Unsupported,
            ImportStatus::Unreadable,
            ImportStatus::TooMany,
            ImportStatus::Dynamic,
        ] {
            let mut r = with_imports(status);
            r.imports.items.clear();
            assert_eq!(
                NavRecord::decode(&r.encode(), 70_200).unwrap(),
                r,
                "{status:?}"
            );
        }
    }

    #[test]
    fn rejects_bad_import_tables() {
        let b = with_imports(ImportStatus::Complete).encode();
        assert!(NavRecord::decode(&b, 70_100).is_err(), "past content end");
        for i in 0..b.len() {
            for bit in 0..8 {
                let mut c = b.clone();
                c[i] ^= 1 << bit;
                assert!(NavRecord::decode(&c, 70_200).is_err(), "byte {i} bit {bit}");
            }
        }
        // A table that lists names, of a tree with errors.
        let mut bad = with_imports(ImportStatus::Complete);
        bad.has_errors = true;
        assert!(bad.validate(70_200).is_err());
        // Names on a table that says it lists none.
        for status in [
            ImportStatus::Unsupported,
            ImportStatus::Unreadable,
            ImportStatus::TooMany,
        ] {
            assert!(with_imports(status).validate(70_200).is_err(), "{status:?}");
        }
        let mut bad = with_imports(ImportStatus::Complete);
        bad.imports.items.swap(0, 3); // out of order
        assert!(bad.validate(70_200).is_err());
        let mut bad = with_imports(ImportStatus::Complete);
        bad.imports.items[0].module.len = 0;
        assert!(bad.validate(70_200).is_err());
        let mut bad = with_imports(ImportStatus::Complete);
        bad.imports.items[1].member = Some(Span {
            start: 70_199,
            len: 2,
        });
        assert!(bad.validate(70_200).is_err());
        let mut bad = with_imports(ImportStatus::Complete);
        bad.imports.items[1].local = Local::Named(Span { start: 5, len: 0 });
        assert!(bad.validate(70_200).is_err());
        let mut bad = with_imports(ImportStatus::Complete);
        let one = bad.imports.items[0];
        bad.imports.items = vec![one; MAX_IMPORTS + 1];
        assert!(bad.validate(70_200).is_err());
        // A failure status carries no table.
        let mut bad = NavRecord::failed(Status::Crash);
        bad.imports.status = ImportStatus::Complete;
        assert!(bad.validate(10).is_err());
    }

    /// The body of a record that holds an import table alone, up to the
    /// table, and a seal for what a test appends to it.
    fn sealed(table: &[u8]) -> Vec<u8> {
        let mut b = vec![0, 0, 0, 0, 0];
        b.extend_from_slice(table);
        let crc = crc32(&b);
        b.extend_from_slice(&crc.to_le_bytes());
        b
    }

    /// One count, offset or length of the import table changed and the
    /// checksum made again: the decoder's own rules must refuse it. The
    /// table is `status, count, { delta, len, form, [member], [local] }`.
    #[test]
    fn rejects_resealed_import_tables() {
        let var = |v: u64| {
            let mut b = Vec::new();
            put(&mut b, v);
            b
        };
        // `import a.b` as x, at 4..7, with member 8..9 and local 10..11.
        let fields: [Vec<u8>; 9] = [
            vec![0],  // complete
            vec![1],  // one import
            vec![4],  // module start
            vec![3],  // module length
            vec![4],  // a name, with a member
            vec![8],  // member start
            vec![1],  // member length
            vec![10], // local start
            vec![1],  // local length
        ];
        const LEN: u64 = 20;
        let good = sealed(&fields.concat());
        let r = NavRecord::decode(&good, LEN).unwrap();
        assert_eq!(r.imports.items.len(), 1);
        assert_eq!(r.encode(), good);
        let refused = |at: usize, with: Vec<u8>, why: &str| {
            let mut f = fields.clone();
            f[at] = with;
            let bytes = sealed(&f.concat());
            match NavRecord::decode(&bytes, LEN) {
                Err(RecordError(got)) => assert_eq!(got, why, "field {at}"),
                Ok(r) => panic!("field {at}: {r:?}"),
            }
        };
        // The count: over what follows, over the cap, one too many or few.
        for n in [100, 1 << 31, u64::from(u32::MAX), u64::MAX >> 1, u64::MAX] {
            refused(1, var(n), "list length exceeds the record");
        }
        refused(1, vec![2], "truncated");
        refused(1, vec![0], "trailing bytes");
        // Each offset past the content, past 32 bits, past 64.
        refused(2, var(LEN), "import out of bounds");
        refused(2, var(1 << 32), "offset out of range");
        refused(2, var(u64::MAX), "offset out of range");
        for (at, out) in [(5, LEN), (7, LEN)] {
            refused(at, var(out), "import out of bounds");
            refused(at, var(u64::from(u32::MAX)), "import out of bounds");
            refused(at, var(u64::MAX), "offset out of range");
        }
        // Each length: none, past the content, past 32 bits.
        for at in [3, 6, 8] {
            refused(at, vec![0], "import out of bounds");
            refused(at, var(LEN), "import out of bounds");
            refused(at, var(u64::from(u32::MAX)), "import out of bounds");
            refused(at, var(1 << 32), "offset out of range");
        }
        // The second start is a difference: the sum must not wrap.
        let mut two = fields.to_vec();
        two[1] = vec![2];
        two.extend([var(u64::MAX - 2), vec![1], vec![3]]);
        assert_eq!(
            NavRecord::decode(&sealed(&two.concat()), LEN),
            Err(RecordError("offset overflow"))
        );
        // More imports than any file has, in a record long enough for them.
        let mut many = vec![0];
        put(&mut many, MAX_IMPORTS as u64 + 1);
        for _ in 0..=MAX_IMPORTS {
            many.extend([0, 1, 3]);
        }
        assert_eq!(
            NavRecord::decode(&sealed(&many), LEN),
            Err(RecordError("too many imports"))
        );
    }

    /// Every byte of a table set to every value, and every cut, each
    /// resealed: an error, or a record that is valid and written back as
    /// the same bytes. Nothing panics.
    #[test]
    fn resealed_mutations_of_an_import_table_never_panic() {
        let whole = with_imports(ImportStatus::Dynamic).encode();
        let body = &whole[..whole.len() - 4];
        let seal = |b: &[u8]| {
            let mut b = b.to_vec();
            let crc = crc32(&b);
            b.extend_from_slice(&crc.to_le_bytes());
            b
        };
        let mut refused = 0;
        for i in 5..body.len() {
            assert!(NavRecord::decode(&seal(&body[..i]), 70_200).is_err());
            for v in 0..=u8::MAX {
                let mut b = body.to_vec();
                b[i] = v;
                let b = seal(&b);
                match NavRecord::decode(&b, 70_200) {
                    Ok(r) => assert_eq!(r.encode(), b, "byte {i} = {v}"),
                    Err(_) => refused += 1,
                }
            }
        }
        assert!(refused > 1000, "{refused}");
    }

    #[test]
    fn round_trip() {
        let r = sample();
        let b = r.encode();
        assert_eq!(NavRecord::decode(&b, 70_200).unwrap(), r);
        for s in [
            Status::TooLarge,
            Status::LongLines,
            Status::TooDeep,
            Status::ParseBudget,
            Status::NodeBudget,
            Status::Timeout {
                backstop_ms: 10_000,
            },
            Status::Crash,
            Status::GrammarUnavailable,
        ] {
            let r = NavRecord::failed(s);
            assert_eq!(NavRecord::decode(&r.encode(), 0).unwrap(), r);
            assert!(s.reason().is_some());
        }
    }

    #[test]
    fn rejects_out_of_bounds_and_every_flipped_byte() {
        let b = sample().encode();
        assert!(NavRecord::decode(&b, 70_199).is_err(), "past content end");
        for i in 0..b.len() {
            for bit in 0..8 {
                let mut c = b.clone();
                c[i] ^= 1 << bit;
                assert!(NavRecord::decode(&c, 70_200).is_err(), "byte {i} bit {bit}");
            }
        }
        assert!(NavRecord::decode(&b[..b.len() - 1], 70_200).is_err());
        assert!(NavRecord::decode(&[], 70_200).is_err());
    }

    /// Structurally bad records with a valid CRC: the validation, not the
    /// CRC, must reject them.
    #[test]
    fn rejects_structurally_bad_records() {
        let reseal = |mut body: Vec<u8>| {
            let crc = crc32(&body);
            body.extend_from_slice(&crc.to_le_bytes());
            body
        };
        let mut bad = sample();
        bad.defs[1].start = 4; // overlaps the first def
        assert!(bad.validate(70_200).is_err());
        let mut bad = sample();
        bad.defs.swap(0, 1); // out of order
        assert!(bad.validate(70_200).is_err());
        let mut bad = sample();
        bad.defs[0].start = 120; // inside the error span
        bad.defs[0].len = 2;
        assert_eq!(
            bad.validate(70_200),
            Err(RecordError("def inside an error region"))
        );
        let mut bad = sample();
        bad.noncode[1].start = 1; // overlaps the comment
        assert!(bad.validate(70_200).is_err());
        let mut bad = NavRecord::failed(Status::Crash);
        bad.defs.push(Def {
            start: 0,
            len: 1,
            kind: DefKind::Field,
        });
        assert!(bad.validate(10).is_err());
        let mut bad = sample();
        bad.has_errors = false;
        assert!(bad.validate(70_200).is_err());
        let mut bad = sample();
        bad.defs[0].len = 0;
        assert!(bad.validate(70_200).is_err());
        // Unknown status, kind and trailing bytes, resealed.
        assert!(NavRecord::decode(&reseal(vec![9, 0, 0, 0, 0]), 0).is_err());
        assert!(NavRecord::decode(&reseal(vec![0, 0, 1, 0, 1, 11, 0, 0]), 5).is_err());
        assert!(NavRecord::decode(&reseal(vec![0, 0, 0, 0, 0, 1, 0, 0]), 0).is_err());
        // Unknown import status and form.
        assert!(NavRecord::decode(&reseal(vec![0, 0, 0, 0, 0, 5, 0]), 0).is_err());
        assert!(NavRecord::decode(&reseal(vec![0, 0, 0, 0, 0, 0, 1, 0, 1, 8]), 5).is_err());
        assert!(NavRecord::decode(&reseal(vec![0, 0, 0, 0, 0, 0, 1, 0, 1, 1]), 5).is_ok());
        assert!(NavRecord::decode(&reseal(vec![0, 2, 0, 0, 0]), 0).is_err());
        // A hostile list length cannot allocate.
        let mut huge = vec![0, 0];
        put(&mut huge, u64::MAX >> 1);
        assert!(NavRecord::decode(&reseal(huge), 0).is_err());
        // Non-canonical varint.
        assert!(NavRecord::decode(&reseal(vec![0, 0, 0x80, 0x00, 0, 0]), 0).is_err());
        assert!(NavRecord::decode(&reseal(vec![0, 0, 0, 0, 0, 1, 0]), 0).is_ok());
    }

    #[test]
    fn overlaps_any_is_exact() {
        let e = [
            ErrorSpan { start: 10, len: 5 },
            ErrorSpan { start: 20, len: 1 },
        ];
        assert!(!overlaps_any(&e, 0, 10));
        assert!(overlaps_any(&e, 0, 11));
        assert!(overlaps_any(&e, 14, 1));
        assert!(!overlaps_any(&e, 15, 5));
        assert!(overlaps_any(&e, 15, 6));
        assert!(!overlaps_any(&e, 21, 100));
        assert!(!overlaps_any(&[], 0, 100));
    }
}
