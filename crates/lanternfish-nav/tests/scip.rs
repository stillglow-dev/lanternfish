//! The SCIP reader on hand-encoded indexes: what it keeps, what it drops
//! and says, and what it refuses whole.

use lanternfish_nav::scip::{
    DropReason, PositionEncoding, ScipError, ScipLimits, ScipRange, byte_range, read, role,
};

// ------------------------------------------------------------ wire encoder

fn varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

/// A length-delimited field.
fn len(field: u32, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    varint(u64::from(field << 3 | 2), &mut out);
    varint(body.len() as u64, &mut out);
    out.extend_from_slice(body);
    out
}

/// A varint field (an `int32` is sign-extended to 64 bits).
fn int(field: u32, v: i64) -> Vec<u8> {
    let mut out = Vec::new();
    varint(u64::from(field << 3), &mut out);
    varint(v as u64, &mut out);
    out
}

fn packed(field: u32, vs: &[i64]) -> Vec<u8> {
    let mut body = Vec::new();
    for v in vs {
        varint(*v as u64, &mut body);
    }
    len(field, &body)
}

fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}

/// An occurrence with the old packed range.
fn occ(range: &[i64], symbol: &str, roles: i64) -> Vec<u8> {
    len(
        2,
        &cat(&[packed(1, range), len(2, symbol.as_bytes()), int(3, roles)]),
    )
}

fn doc(path: &str, encoding: i64, parts: &[Vec<u8>]) -> Vec<u8> {
    let mut body = cat(&[len(1, path.as_bytes()), int(6, encoding)]);
    body.extend(cat(parts));
    len(2, &body)
}

fn metadata() -> Vec<u8> {
    len(
        1,
        &cat(&[
            len(2, &cat(&[len(1, b"scip-test"), len(2, b"1.2.3")])),
            len(3, b"file:///build/machine/secret-root"),
        ]),
    )
}

fn lim() -> ScipLimits {
    ScipLimits::default()
}

const SYM: &str = "scip-go gomod example.com/lib v1.2.0 codec/NewDecoder().";

// ------------------------------------------------------------------- tests

#[test]
fn a_document_is_read_with_both_range_forms() {
    let typed_single = len(
        2,
        &cat(&[
            // The old form says line 9; the typed form wins.
            packed(1, &[9, 9, 9]),
            len(8, &cat(&[int(1, 4), int(2, 2), int(3, 12)])),
            len(2, SYM.as_bytes()),
        ]),
    );
    let typed_multi = len(
        2,
        &cat(&[
            len(9, &cat(&[int(1, 5), int(2, 0), int(3, 7), int(4, 1)])),
            len(2, b"local 3"),
            int(3, i64::from(role::DEFINITION | 0x4000)),
        ]),
    );
    let relationship = len(
        3,
        &cat(&[
            len(1, b"s Dog#sound()."),
            len(3, b"documentation that is skipped"),
            len(
                4,
                &cat(&[len(1, b"s Animal#sound()."), int(2, 1), int(3, 1)]),
            ),
        ]),
    );
    let bytes = cat(&[
        metadata(),
        doc(
            "src/a.go",
            1,
            &[
                occ(&[1, 5, 15], SYM, i64::from(role::IMPORT)),
                occ(&[2, 0, 3, 4], SYM, 0),
                typed_single,
                typed_multi,
                // Highlighting only: no symbol.
                len(2, &cat(&[packed(1, &[0, 0, 1]), int(5, 4)])),
                relationship,
                // The document text and an unknown field are skipped.
                len(5, b"package a\n"),
                len(99, b"future"),
                int(98, 7),
            ],
        ),
        // External symbols are not kept.
        len(3, &len(1, b"s External#")),
    ]);
    let idx = read(&bytes, &lim()).unwrap();
    assert_eq!(
        (idx.tool_name.as_str(), idx.tool_version.as_str()),
        ("scip-test", "1.2.3")
    );
    assert!(idx.dropped.is_empty(), "{:?}", idx.dropped);
    assert_eq!(idx.documents.len(), 1);
    let d = &idx.documents[0];
    assert_eq!(d.path, "src/a.go");
    assert_eq!(d.encoding, PositionEncoding::Utf8);
    assert_eq!(d.unnamed, 1);
    let got: Vec<_> = d
        .occurrences
        .iter()
        .map(|o| {
            let r = o.range;
            (
                r.start_line,
                r.start_char,
                r.end_line,
                r.end_char,
                o.symbol.as_str(),
                o.roles,
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (1, 5, 1, 15, SYM, role::IMPORT),
            (2, 0, 3, 4, SYM, 0),
            (4, 2, 4, 12, SYM, 0),
            // A bit the schema does not name is dropped.
            (5, 0, 7, 1, "local 3", role::DEFINITION),
        ]
    );
    assert_eq!(d.symbols.len(), 1);
    assert_eq!(d.symbols[0].symbol, "s Dog#sound().");
    let r = &d.symbols[0].relationships[0];
    assert_eq!(r.symbol, "s Animal#sound().");
    assert!(r.is_reference && r.is_implementation && !r.is_type_definition && !r.is_definition);
    // Nothing of the build machine's root is kept.
    assert!(!format!("{idx:?}").contains("secret-root"));
}

#[test]
fn an_empty_index_and_unpacked_ranges_are_read() {
    assert_eq!(read(&[], &lim()).unwrap().documents.len(), 0);
    // `repeated int32` written unpacked, one varint field per element.
    let o = len(2, &cat(&[int(1, 3), int(1, 1), int(1, 2), len(2, b"s x.")]));
    let idx = read(&doc("a.py", 3, &[o]), &lim()).unwrap();
    let d = &idx.documents[0];
    assert_eq!(d.encoding, PositionEncoding::Utf32);
    assert_eq!(
        d.occurrences[0].range,
        ScipRange {
            start_line: 3,
            start_char: 1,
            end_line: 3,
            end_char: 2
        }
    );
}

#[test]
fn a_document_that_breaks_a_rule_is_dropped_whole_and_said() {
    let good = |p: &str| doc(p, 1, &[occ(&[0, 0, 1], "s x.", 0)]);
    let long = "s ".to_string() + &"x".repeat(5000);
    let cases: Vec<(Vec<u8>, Option<&str>, DropReason)> = vec![
        (good(""), Some(""), DropReason::BadPath),
        (
            good("/etc/passwd"),
            Some("/etc/passwd"),
            DropReason::BadPath,
        ),
        (good("a/../b.go"), Some("a/../b.go"), DropReason::BadPath),
        (good("a//b.go"), Some("a//b.go"), DropReason::BadPath),
        (good("./a.go"), Some("./a.go"), DropReason::BadPath),
        (good("a/b/"), Some("a/b/"), DropReason::BadPath),
        (good("a\nb.go"), Some("a\nb.go"), DropReason::BadPath),
        (
            len(
                2,
                &cat(&[len(1, &[0xff, 0xfe]), occ(&[0, 0, 1], "s x.", 0)]),
            ),
            None,
            DropReason::BadPath,
        ),
        // No path at all.
        (
            len(2, &occ(&[0, 0, 1], "s x.", 0)),
            None,
            DropReason::BadPath,
        ),
        (
            doc("r.go", 1, &[occ(&[0, 0], "s x.", 0)]),
            Some("r.go"),
            DropReason::BadRange,
        ),
        (
            doc("r.go", 1, &[occ(&[0, 0, 1, 2, 3], "s x.", 0)]),
            Some("r.go"),
            DropReason::BadRange,
        ),
        (
            doc("r.go", 1, &[occ(&[0, -1, 1], "s x.", 0)]),
            Some("r.go"),
            DropReason::BadRange,
        ),
        (
            doc("r.go", 1, &[occ(&[0, 5, 4], "s x.", 0)]),
            Some("r.go"),
            DropReason::BadRange,
        ),
        (
            doc("r.go", 1, &[occ(&[2, 0, 1, 0], "s x.", 0)]),
            Some("r.go"),
            DropReason::BadRange,
        ),
        (
            doc("r.go", 1, &[occ(&[0, 0, 1 << 40], "s x.", 0)]),
            Some("r.go"),
            DropReason::BadRange,
        ),
        // A symbol with no range.
        (
            doc("r.go", 1, &[len(2, &len(2, b"s x."))]),
            Some("r.go"),
            DropReason::BadRange,
        ),
        (
            doc("s.go", 1, &[occ(&[0, 0, 1], &long, 0)]),
            Some("s.go"),
            DropReason::BadSymbol,
        ),
        (
            doc(
                "s.go",
                1,
                &[len(
                    2,
                    &cat(&[packed(1, &[0, 0, 1]), len(2, &[0xc0, 0x20])]),
                )],
            ),
            Some("s.go"),
            DropReason::BadSymbol,
        ),
        (
            doc("e.go", 9, &[occ(&[0, 0, 1], "s x.", 0)]),
            Some("e.go"),
            DropReason::BadEncoding,
        ),
    ];
    for (bad, path, reason) in cases {
        // A good document on each side stays, whatever the one between.
        let bytes = cat(&[good("before.go"), bad, good("after.go")]);
        let idx = read(&bytes, &lim()).unwrap_or_else(|e| panic!("{path:?}: {e:?}"));
        let paths: Vec<_> = idx.documents.iter().map(|d| d.path.as_str()).collect();
        assert_eq!(paths, ["before.go", "after.go"], "{path:?} {reason:?}");
        assert_eq!(idx.dropped.len(), 1, "{path:?}");
        assert_eq!(idx.dropped[0].reason, reason, "{path:?}");
        assert_eq!(idx.dropped[0].path.as_deref(), path);
    }
}

#[test]
fn a_second_document_of_a_path_is_dropped_and_the_first_stays() {
    let a = doc("a.go", 1, &[occ(&[0, 0, 1], "s first.", 0)]);
    let b = doc("a.go", 1, &[occ(&[0, 0, 1], "s second.", 0)]);
    let idx = read(&cat(&[a, b]), &lim()).unwrap();
    assert_eq!(idx.documents.len(), 1);
    assert_eq!(idx.documents[0].occurrences[0].symbol, "s first.");
    assert_eq!(idx.dropped[0].reason, DropReason::DuplicatePath);
}

#[test]
fn per_document_limits_drop_the_document_and_index_limits_refuse_the_index() {
    let three = doc(
        "big.go",
        1,
        &[
            occ(&[0, 0, 1], "s x.", 0),
            occ(&[1, 0, 1], "s x.", 0),
            occ(&[2, 0, 1], "s x.", 0),
        ],
    );
    let small = doc("small.go", 1, &[occ(&[0, 0, 1], "s x.", 0)]);
    let bytes = cat(&[three.clone(), small.clone()]);

    let l = ScipLimits {
        doc_occurrences: 2,
        ..lim()
    };
    let idx = read(&bytes, &l).unwrap();
    assert_eq!(idx.documents.len(), 1);
    assert_eq!(idx.documents[0].path, "small.go");
    assert_eq!(idx.dropped[0].reason, DropReason::TooMany);
    assert_eq!(idx.dropped[0].path.as_deref(), Some("big.go"));

    let l = ScipLimits {
        path_bytes: 5,
        ..lim()
    };
    assert_eq!(read(&bytes, &l).unwrap().dropped.len(), 2);

    assert_eq!(
        read(
            &bytes,
            &ScipLimits {
                occurrences: 3,
                ..lim()
            }
        ),
        Err(ScipError::TooLarge("occurrences"))
    );
    assert_eq!(
        read(
            &bytes,
            &ScipLimits {
                documents: 1,
                ..lim()
            }
        ),
        Err(ScipError::TooLarge("documents"))
    );
    assert_eq!(
        read(
            &bytes,
            &ScipLimits {
                index_bytes: bytes.len() - 1,
                ..lim()
            }
        ),
        Err(ScipError::TooLarge("index bytes"))
    );
    // Dropped documents count toward the document limit too: a flood of
    // bad ones is refused, not listed without end.
    let bad = doc("/x", 1, &[]);
    assert_eq!(
        read(
            &cat(&[bad.clone(), bad.clone(), bad]),
            &ScipLimits {
                documents: 2,
                ..lim()
            }
        ),
        Err(ScipError::TooLarge("documents"))
    );
}

#[test]
fn bytes_that_are_not_an_index_are_refused_whole() {
    let good = doc("a.go", 1, &[occ(&[0, 0, 1], "s x.", 0)]);
    // Cut anywhere inside: truncated or malformed, never a partial read.
    for cut in 1..good.len() {
        let r = read(&good[..cut], &lim());
        assert!(
            matches!(r, Err(ScipError::Truncated | ScipError::Malformed(_))),
            "cut {cut}: {r:?}"
        );
    }
    let cases: Vec<(Vec<u8>, &str)> = vec![
        // Field number zero.
        (vec![0x02, 0x00], "field 0"),
        // A group start, which proto3 does not have.
        (vec![0x0b], "group"),
        // A varint of eleven bytes.
        (cat(&[vec![0x10], vec![0xff; 10], vec![0x01]]), "varint"),
        // `documents` as a varint.
        (int(2, 5), "wire type"),
        // A document whose path is a varint.
        (len(2, &int(1, 5)), "wire type"),
        // A length past the end.
        (vec![0x12, 0xff, 0xff, 0xff, 0xff, 0x0f], "length"),
    ];
    for (bytes, what) in cases {
        let r = read(&bytes, &lim());
        assert!(
            matches!(r, Err(ScipError::Truncated | ScipError::Malformed(_))),
            "{what}: {r:?}"
        );
    }
    // Fixed-width fields of unknown numbers are skipped by their width.
    // Field 50 as fixed32, field 51 as fixed64.
    let mut fixed = vec![0x95, 0x03, 1, 2, 3, 4];
    fixed.extend([0x99, 0x03, 1, 2, 3, 4, 5, 6, 7, 8]);
    fixed.extend(good.clone());
    assert_eq!(read(&fixed, &lim()).unwrap().documents.len(), 1);
}

#[test]
fn reading_is_deterministic_and_never_panics_on_mutations() {
    let base = cat(&[
        metadata(),
        doc(
            "a.go",
            2,
            &[occ(&[1, 5, 15], SYM, 1), occ(&[2, 0, 3, 4], SYM, 0)],
        ),
        doc("b/c.ts", 2, &[occ(&[0, 0, 1], "local 1", 0)]),
    ]);
    assert_eq!(read(&base, &lim()), read(&base, &lim()));
    // Every single-byte change and every cut: an answer or an error.
    for i in 0..base.len() {
        for b in [0x00u8, 0x01, 0x7f, 0x80, 0xff] {
            let mut m = base.clone();
            m[i] = b;
            let _ = read(&m, &lim());
            let _ = read(&m[..i], &lim());
        }
    }
}

#[test]
fn a_range_becomes_bytes_only_where_it_lands_exactly() {
    // Line 1 holds a two-byte, a three-byte and a four-byte character.
    let content = "ab\né€🚀 Woo\r\nlast".as_bytes();
    let r = |sl, sc, el, ec| ScipRange {
        start_line: sl,
        start_char: sc,
        end_line: el,
        end_char: ec,
    };
    let line1 = 3;
    // "Woo" starts after é (2) € (3) 🚀 (4) and a space: byte 10 of the line.
    let woo = line1 + 10..line1 + 13;
    assert_eq!(
        byte_range(content, PositionEncoding::Utf8, r(1, 10, 1, 13)),
        Some(woo.clone())
    );
    // UTF-16: é 1, € 1, 🚀 2, space 1.
    assert_eq!(
        byte_range(content, PositionEncoding::Utf16, r(1, 5, 1, 8)),
        Some(woo.clone())
    );
    // UTF-32: one each.
    assert_eq!(
        byte_range(content, PositionEncoding::Utf32, r(1, 4, 1, 7)),
        Some(woo.clone())
    );
    // Across lines, and an empty range at the very end.
    assert_eq!(
        byte_range(content, PositionEncoding::Utf8, r(0, 1, 2, 2)),
        Some(1..content.len() - 2)
    );
    let end = content.len();
    assert_eq!(
        byte_range(content, PositionEncoding::Utf8, r(2, 4, 2, 4)),
        Some(end..end)
    );
    // The end of a line is before its line break.
    assert_eq!(
        byte_range(content, PositionEncoding::Utf8, r(0, 0, 0, 2)),
        Some(0..2)
    );

    // Inside a character, past the line, past the file: no range.
    for (enc, range) in [
        (PositionEncoding::Utf8, r(1, 1, 1, 2)),
        (PositionEncoding::Utf16, r(1, 3, 1, 5)),
        (PositionEncoding::Utf8, r(0, 0, 0, 3)),
        (PositionEncoding::Utf32, r(1, 0, 1, 99)),
        (PositionEncoding::Utf8, r(3, 0, 3, 0)),
        (PositionEncoding::Utf8, r(2, 0, 2, 5)),
    ] {
        assert_eq!(byte_range(content, enc, range), None, "{enc:?} {range:?}");
    }
    // Unspecified: only where every encoding agrees (ASCII before it).
    assert_eq!(
        byte_range(content, PositionEncoding::Unspecified, r(0, 0, 0, 2)),
        Some(0..2)
    );
    assert_eq!(
        byte_range(content, PositionEncoding::Unspecified, r(2, 1, 2, 4)),
        Some(end - 3..end)
    );
    assert_eq!(
        byte_range(content, PositionEncoding::Unspecified, r(1, 5, 1, 8)),
        None
    );
    // A line that is not UTF-8 has byte positions and no others.
    let raw = b"ok\n\xff\xfe x\n";
    assert_eq!(
        byte_range(raw, PositionEncoding::Utf8, r(1, 3, 1, 4)),
        Some(6..7)
    );
    assert_eq!(
        byte_range(raw, PositionEncoding::Utf16, r(1, 3, 1, 4)),
        None
    );
}

// ----------------------------------------------------------------- binding

use lanternfish_nav::scip::{BindError, bind};

fn one_doc(encoding: i64, occs: &[Vec<u8>]) -> lanternfish_nav::scip::ScipDocument {
    read(&doc("a.go", encoding, occs), &lim())
        .unwrap()
        .documents
        .remove(0)
}

#[test]
fn a_document_binds_to_the_bytes_it_was_made_from() {
    let content = "package a\n\nfunc é() { NewDecoder(); NewDecoder() }\n".as_bytes();
    // UTF-16 columns: `é` is one unit, two bytes.
    let d = one_doc(
        2,
        &[
            occ(&[2, 25, 35], "s lib NewDecoder().", 0),
            occ(&[2, 5, 6], "s a é().", i64::from(role::DEFINITION)),
            occ(&[2, 11, 21], "s lib NewDecoder().", 0),
            // The same occurrence twice is one.
            occ(&[2, 11, 21], "s lib NewDecoder().", 0),
            occ(&[0, 8, 9], "local 1", 0),
        ],
    );
    let b = bind(&d, content).unwrap();
    assert_eq!(b.symbols, ["local 1", "s a é().", "s lib NewDecoder()."]);
    let got: Vec<_> = b
        .occurrences
        .iter()
        .map(|o| {
            let text = &content[o.start as usize..(o.start + o.len) as usize];
            (
                std::str::from_utf8(text).unwrap(),
                b.symbols[o.symbol as usize].as_str(),
                o.roles,
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("a", "local 1", 0),
            ("é", "s a é().", role::DEFINITION),
            ("NewDecoder", "s lib NewDecoder().", 0),
            ("NewDecoder", "s lib NewDecoder().", 0),
        ]
    );
    // The same document, the same bytes: the same result.
    assert_eq!(bind(&d, content).unwrap(), b);
}

#[test]
fn a_document_made_from_other_bytes_does_not_bind_at_all() {
    let d = one_doc(
        1,
        &[
            occ(&[0, 0, 7], "s x.", 0),
            occ(&[5, 0, 3], "s y.", 0),
            occ(&[0, 8, 9], "s z.", 0),
        ],
    );
    // The file has one line: the second occurrence is past its end.
    assert_eq!(bind(&d, b"package a\n"), Err(BindError::Range(1)));
    // A column inside a character.
    let d = one_doc(1, &[occ(&[0, 1, 2], "s x.", 0)]);
    assert_eq!(bind(&d, "é\n".as_bytes()), Err(BindError::Range(0)));
    // No occurrences bind to anything, the empty file included.
    let d = one_doc(1, &[]);
    assert_eq!(bind(&d, b"").unwrap().occurrences, []);
}

#[test]
fn binding_many_ranges_of_a_long_file_is_not_quadratic() {
    // 50,000 lines and as many occurrences: a line table, not a scan per
    // range. Bounded by time only loosely; a quadratic walk takes minutes.
    let content: String = (0..50_000).map(|i| format!("x{i}\n")).collect();
    let occs: Vec<Vec<u8>> = (0..50_000).map(|i| occ(&[i, 0, 1], "s x.", 0)).collect();
    let d = one_doc(1, &occs);
    let t = std::time::Instant::now();
    let b = bind(&d, content.as_bytes()).unwrap();
    assert_eq!(b.occurrences.len(), 50_000);
    assert!(
        t.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        t.elapsed()
    );
}

// ------------------------------------------------------------ stored form

use lanternfish_nav::scip::{Bound, StoredError};

fn bound_sample() -> (Bound, usize) {
    let content = "package a\n\nfunc é() { NewDecoder(); NewDecoder() }\n".as_bytes();
    let mut index = doc(
        "a.go",
        2,
        &[
            occ(&[2, 25, 35], "s lib NewDecoder().", 0),
            occ(&[2, 5, 6], "s a é().", i64::from(role::DEFINITION)),
            occ(&[2, 11, 21], "s lib NewDecoder().", 0),
        ],
    );
    // No relationships in this helper's documents: add them by hand.
    let _ = &mut index;
    let d = read(&index, &lim()).unwrap().documents.remove(0);
    let mut b = bind(&d, content).unwrap();
    b.relationships = vec![lanternfish_nav::scip::ScipSymbol {
        symbol: "s a é().".into(),
        relationships: vec![lanternfish_nav::scip::ScipRelationship {
            symbol: "s lib Iface#m().".into(),
            is_reference: true,
            is_implementation: true,
            is_type_definition: false,
            is_definition: false,
        }],
    }];
    (b, content.len())
}

#[test]
fn a_bound_document_is_stored_and_read_back_the_same() {
    let (b, len) = bound_sample();
    let bytes = b.encode();
    assert_eq!(Bound::decode(&bytes, len as u64).unwrap(), b);
    // The same document: the same bytes.
    assert_eq!(b.encode(), bytes);
    // The empty document too.
    let e = Bound {
        symbols: vec![],
        occurrences: vec![],
        relationships: vec![],
    };
    assert_eq!(Bound::decode(&e.encode(), 0).unwrap(), e);
}

#[test]
fn stored_bytes_that_are_not_this_blobs_document_are_refused() {
    let (b, len) = bound_sample();
    let bytes = b.encode();
    // Any one byte changed, or any shorter length.
    for i in 0..bytes.len() {
        let mut x = bytes.clone();
        x[i] ^= 0x41;
        assert!(Bound::decode(&x, len as u64).is_err(), "byte {i}");
        assert!(
            Bound::decode(&bytes[..i], len as u64).is_err(),
            "cut at {i}"
        );
    }
    // A blob shorter than the ranges.
    assert_eq!(
        Bound::decode(&bytes, 20),
        Err(StoredError("range outside the content"))
    );
}

#[test]
fn a_resealed_document_that_breaks_a_rule_is_refused() {
    // The checksum is no defence against a writer: every rule is checked
    // on the values. Each case is a valid document with one thing wrong,
    // encoded as a writer would.
    let (good, len) = bound_sample();
    type Breaker = Box<dyn Fn(&mut Bound)>;
    let cases: Vec<(&str, Breaker)> = vec![
        ("symbols unsorted", Box::new(|b| b.symbols.swap(0, 1))),
        (
            "symbol twice",
            Box::new(|b| b.symbols[1] = b.symbols[0].clone()),
        ),
        ("symbol index", Box::new(|b| b.occurrences[0].symbol = 9)),
        (
            "occurrences unsorted",
            Box::new(|b| b.occurrences.swap(0, 1)),
        ),
        (
            "occurrence twice",
            Box::new(|b| b.occurrences[1] = b.occurrences[0]),
        ),
        (
            "range past the end",
            Box::new(|b| b.occurrences[2].len = 4000),
        ),
        ("empty symbol", Box::new(|b| b.symbols[0] = String::new())),
        (
            "relationships unsorted",
            Box::new(|b| {
                let mut second = b.relationships[0].clone();
                second.symbol = "a".into();
                b.relationships.push(second);
            }),
        ),
    ];
    assert!(Bound::decode(&good.encode_unchecked(), len as u64).is_ok());
    for (what, breaker) in cases {
        let mut b = good.clone();
        breaker(&mut b);
        assert!(
            Bound::decode(&b.encode_unchecked(), len as u64).is_err(),
            "{what}"
        );
    }
}
