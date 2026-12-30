//! The SCIP reader on hand-encoded indexes: what it keeps, what it drops
//! and says, and what it refuses whole.

use lanternfish_nav::scip::{
    DropReason, PositionEncoding, ScipError, ScipIndex, ScipLimits, ScipRange, TextEncoding,
    byte_range, read, role,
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

/// Read an index of these fields after its metadata.
fn read_docs(fields: &[u8], limits: &ScipLimits) -> Result<ScipIndex, ScipError> {
    read(&cat(&[metadata(), fields.to_vec()]), limits)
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
fn an_index_without_documents_and_unpacked_ranges_are_read() {
    assert_eq!(read(&metadata(), &lim()).unwrap().documents.len(), 0);
    // `repeated int32` written unpacked, one varint field per element.
    let o = len(2, &cat(&[int(1, 3), int(1, 1), int(1, 2), len(2, b"s x.")]));
    let idx = read_docs(&doc("a.py", 3, &[o]), &lim()).unwrap();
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
        let idx = read_docs(&bytes, &lim()).unwrap_or_else(|e| panic!("{path:?}: {e:?}"));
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
    let idx = read_docs(&cat(&[a, b]), &lim()).unwrap();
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
    let idx = read_docs(&bytes, &l).unwrap();
    assert_eq!(idx.documents.len(), 1);
    assert_eq!(idx.documents[0].path, "small.go");
    assert_eq!(idx.dropped[0].reason, DropReason::TooMany);
    assert_eq!(idx.dropped[0].path.as_deref(), Some("big.go"));

    let l = ScipLimits {
        path_bytes: 5,
        ..lim()
    };
    assert_eq!(read_docs(&bytes, &l).unwrap().dropped.len(), 2);

    assert_eq!(
        read_docs(
            &bytes,
            &ScipLimits {
                occurrences: 3,
                ..lim()
            }
        ),
        Err(ScipError::TooLarge("occurrences"))
    );
    assert_eq!(
        read_docs(
            &bytes,
            &ScipLimits {
                documents: 1,
                ..lim()
            }
        ),
        Err(ScipError::TooLarge("documents"))
    );
    assert_eq!(
        read_docs(
            &bytes,
            &ScipLimits {
                index_bytes: metadata().len() + bytes.len() - 1,
                ..lim()
            }
        ),
        Err(ScipError::TooLarge("index bytes"))
    );
    // Dropped documents count toward the document limit too: a flood of
    // bad ones is refused, not listed without end.
    let bad = doc("/x", 1, &[]);
    assert_eq!(
        read_docs(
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
fn a_documents_text_is_kept_as_its_digest_only() {
    let with = |text: &[u8]| {
        let d = doc("a.go", 1, &[len(5, text)]);
        read_docs(&d, &lim()).unwrap().documents.remove(0).text
    };
    let t = with(b"package a\n").unwrap();
    assert!(t.is(b"package a\n"));
    assert!(!t.is(b"package b\n") && !t.is(b"package a") && !t.is(b""));
    // proto3's "not set".
    assert_eq!(with(b""), None);
    // A text that is no string is no index.
    assert!(read_docs(&doc("a.go", 1, &[int(5, 1)]), &lim()).is_err());
}

#[test]
fn the_metadata_says_the_files_encoding() {
    for (v, want) in [
        (0, TextEncoding::Unspecified),
        (1, TextEncoding::Utf8),
        (2, TextEncoding::Utf16),
        (3, TextEncoding::Unknown),
    ] {
        assert_eq!(
            read(&len(1, &int(4, v)), &lim()).unwrap().text_encoding,
            want
        );
    }
    assert_eq!(
        read(&metadata(), &lim()).unwrap().text_encoding,
        TextEncoding::Unspecified
    );
}

#[test]
fn a_document_message_over_its_limit_is_dropped() {
    let small = doc("s.go", 1, &[]);
    let big = doc("b.go", 1, &[len(5, &[b'x'; 100])]);
    let l = ScipLimits {
        doc_bytes: 50,
        ..lim()
    };
    let idx = read_docs(&cat(&[big, small]), &l).unwrap();
    assert_eq!(idx.documents.len(), 1);
    assert_eq!(idx.dropped[0].reason, DropReason::TooMany);
    assert_eq!(idx.dropped[0].path.as_deref(), Some("b.go"));
}

/// The caller looks a dropped document's file up by its path.
#[test]
fn a_dropped_documents_good_path_is_kept_whole() {
    let long = "d/".repeat(500) + "a.go";
    let bad = |p: &str| doc(p, 1, &[occ(&[0, 5, 4], "s x.", 0)]);
    let idx = read_docs(&cat(&[bad(&long), bad(&format!("/{long}"))]), &lim()).unwrap();
    assert_eq!(idx.dropped[0].path.as_deref(), Some(long.as_str()));
    assert_eq!(idx.dropped[1].path.as_ref().unwrap().len(), 256);
}

#[test]
fn bytes_that_are_not_an_index_are_refused_whole() {
    let good = doc("a.go", 1, &[occ(&[0, 0, 1], "s x.", 0)]);
    // Cut anywhere inside: truncated or malformed, never a partial read.
    for cut in 1..good.len() {
        let r = read_docs(&good[..cut], &lim());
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
        let r = read_docs(&bytes, &lim());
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
    assert_eq!(read_docs(&fixed, &lim()).unwrap().documents.len(), 1);
}

/// Every index begins with its metadata: a file that does not is no
/// index, or the end of one, and an empty file is a copy that never came.
#[test]
fn an_index_without_its_metadata_first_is_refused() {
    let d = |p: &str| doc(p, 1, &[occ(&[0, 0, 1], "s x.", 0)]);
    assert_eq!(read(&[], &lim()), Err(ScipError::Empty));
    assert_eq!(read(&d("a.go"), &lim()), Err(ScipError::NoMetadata));
    // After a document is too late, and external symbols alone are none.
    assert_eq!(
        read(&cat(&[d("a.go"), metadata()]), &lim()),
        Err(ScipError::NoMetadata)
    );
    assert_eq!(
        read(&len(3, &len(1, b"s External#")), &lim()),
        Err(ScipError::NoMetadata)
    );
    // Nothing goes before it: not an external symbol, not a field of
    // another number, of any wire type.
    let external = len(3, &len(1, b"s External#"));
    for first in [
        external,
        len(9, b"x"),
        int(9, 1),
        vec![0x95, 0x03, 1, 2, 3, 4],
    ] {
        assert_eq!(
            read(&cat(&[first.clone(), metadata(), d("a.go")]), &lim()),
            Err(ScipError::NoMetadata),
            "{first:?}"
        );
    }
    // Two indexes in one file are not one index.
    for twice in [
        cat(&[metadata(), metadata(), d("a.go")]),
        cat(&[metadata(), d("a.go"), metadata(), d("b.go")]),
    ] {
        assert_eq!(
            read(&twice, &lim()),
            Err(ScipError::Malformed("metadata twice"))
        );
    }
}

/// The format has no count and no end mark: a file cut between two
/// documents is a well-formed index with fewer of them. The reader cannot
/// tell, so whoever calls it must know that the file is whole (module
/// comment, "Not decided").
#[test]
fn a_cut_between_documents_is_not_seen_by_the_reader() {
    let docs: Vec<Vec<u8>> = ["a.go", "b.go", "c.go"]
        .iter()
        .map(|p| doc(p, 1, &[occ(&[0, 0, 1], "s x.", 0)]))
        .collect();
    let whole = cat(&[metadata(), cat(&docs)]);
    assert_eq!(read(&whole, &lim()).unwrap().documents.len(), 3);
    let mut cut = metadata().len();
    for n in 0..=docs.len() {
        let idx = read(&whole[..cut], &lim()).unwrap();
        assert_eq!((idx.documents.len(), idx.dropped.len()), (n, 0));
        // One byte more or less is seen.
        assert!(n == docs.len() || read(&whole[..cut + 1], &lim()).is_err());
        assert!(read(&whole[..cut - 1], &lim()).is_err());
        cut += docs.get(n).map_or(0, Vec::len);
    }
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
    read_docs(&doc("a.go", encoding, occs), &lim())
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

/// One line of a mebibyte with 100,000 ranges in it: one pass over the
/// line for all of them, not one for each.
#[test]
fn binding_many_ranges_of_one_long_line_is_not_quadratic() {
    // `é` is one unit and two bytes, so no column is its byte.
    let content = "éx".repeat((1 << 20) / 3);
    let occs: Vec<Vec<u8>> = (0..100_000i64)
        .rev()
        .map(|i| occ(&[0, i * 6 + 1, i * 6 + 2], "s x.", 0))
        .collect();
    for encoding in [2, 3] {
        let d = one_doc(encoding, &occs);
        let t = std::time::Instant::now();
        let b = bind(&d, content.as_bytes()).unwrap();
        assert!(
            t.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            t.elapsed()
        );
        assert_eq!(b.occurrences.len(), 100_000);
        for (i, o) in b.occurrences.iter().enumerate() {
            assert_eq!((o.start as usize, o.len), (i * 9 + 2, 1));
        }
    }
}

/// The ranges of many occurrences land where each would alone, in every
/// encoding, and the first one that does not is the one named.
#[test]
fn binding_agrees_with_each_range_alone() {
    let content = "aé€🚀b\r\n\n  z\n".as_bytes();
    for encoding in 0..4 {
        let all: Vec<[i64; 3]> = (0..4)
            .flat_map(|l| (0..8).flat_map(move |s| (s..8).map(move |e| [l, s, e])))
            .collect();
        let alone: Vec<_> = all
            .iter()
            .map(|r| {
                let d = one_doc(encoding, &[occ(r, "s x.", 0)]);
                let got = byte_range(content, d.encoding, d.occurrences[0].range);
                assert_eq!(bind(&d, content).is_ok(), got.is_some());
                got
            })
            .collect();
        let occs = |keep: &dyn Fn(usize) -> bool| -> Vec<Vec<u8>> {
            (0..all.len())
                .filter(|i| keep(*i))
                .map(|i| occ(&all[i], "s x.", 0))
                .collect()
        };
        let good = one_doc(encoding, &occs(&|i| alone[i].is_some()));
        let mut want: Vec<_> = alone
            .iter()
            .flatten()
            .map(|r| (r.start as u32, r.len() as u32))
            .collect();
        want.sort_unstable();
        want.dedup();
        let got: Vec<_> = bind(&good, content)
            .unwrap()
            .occurrences
            .iter()
            .map(|o| (o.start, o.len))
            .collect();
        assert_eq!(got, want);
        let first = alone.iter().position(Option::is_none).unwrap();
        assert_eq!(
            bind(&one_doc(encoding, &occs(&|_| true)), content),
            Err(BindError::Range(first))
        );
    }
}

/// Two entries for one symbol, both with relationships, are one entry
/// with the relationships of both: what is bound is always stored and
/// read back.
#[test]
fn two_entries_of_one_symbol_bind_to_one() {
    let entry = |to: &[(&str, u32)]| {
        let rels: Vec<Vec<u8>> = to
            .iter()
            .map(|(s, flag)| len(4, &cat(&[len(1, s.as_bytes()), int(*flag, 1)])))
            .collect();
        len(3, &cat(&[len(1, b"s Dog#"), cat(&rels)]))
    };
    let d = one_doc(
        1,
        &[
            entry(&[("s Animal#", 3), ("s Pet#", 3)]),
            entry(&[("s Pet#", 3), ("s Pet#", 2), ("s Wolf#", 4)]),
        ],
    );
    assert_eq!(d.symbols.len(), 2);
    let b = bind(&d, b"x\n").unwrap();
    assert_eq!(b.relationships.len(), 1);
    let got: Vec<_> = b.relationships[0]
        .relationships
        .iter()
        .map(|r| {
            (
                r.symbol.as_str(),
                r.is_reference,
                r.is_implementation,
                r.is_type_definition,
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            ("s Animal#", false, true, false),
            ("s Pet#", false, true, false),
            ("s Pet#", true, false, false),
            ("s Wolf#", false, false, true),
        ]
    );
    assert_eq!(Bound::decode(&b.encode(), 2), Ok(b));
    // A symbol over the stored limit (an index read with larger limits)
    // does not bind.
    let long = format!("s {}.", "x".repeat(5000));
    let wide = ScipLimits {
        symbol_bytes: 10_000,
        ..lim()
    };
    let d = read_docs(&doc("a.go", 1, &[occ(&[0, 0, 1], &long, 0)]), &wide)
        .unwrap()
        .documents
        .remove(0);
    assert_eq!(
        bind(&d, b"x\n"),
        Err(BindError::NotStorable("symbol length"))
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
    let d = read_docs(&index, &lim()).unwrap().documents.remove(0);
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
